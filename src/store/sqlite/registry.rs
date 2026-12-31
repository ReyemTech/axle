use super::SqliteStore;
use super::common::ts;
use crate::store::*;
use sqlx::Row;
use uuid::Uuid;

impl SqliteStore {
    pub(super) async fn set_source_disable(
        &self,
        project: Uuid,
        kind: &str,
        target: &str,
        disabled: bool,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        if disabled {
            sqlx::query("INSERT INTO source_disables(scope_id,project_id,kind,target,created_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING")
                .bind(self.db.scope()).bind(project.to_string()).bind(kind).bind(target).bind(ts::enc(now))
                .execute(&mut *tx).await?;
        } else {
            sqlx::query("DELETE FROM source_disables WHERE scope_id=?1 AND project_id=?2 AND kind=?3 AND target=?4")
                .bind(self.db.scope()).bind(project.to_string()).bind(kind).bind(target)
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn source_disables(&self, project: Uuid) -> StoreResult<Vec<SourceDisable>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id,kind,target,created_at FROM source_disables WHERE scope_id=?1 AND project_id=?2 ORDER BY kind,target")
            .bind(self.db.scope()).bind(project.to_string()).fetch_all(&mut *conn).await?;
        rows.into_iter()
            .map(|r| {
                Ok(SourceDisable {
                    project_id: Uuid::parse_str(&r.try_get::<String, _>("project_id")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    kind: r.try_get("kind")?,
                    target: r.try_get("target")?,
                    created_at: ts::dec(&r.try_get::<String, _>("created_at")?)?,
                })
            })
            .collect()
    }
    pub(super) async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        let row = sqlx::query("INSERT INTO sources(scope_id,id,repo,path,ref,rev,policy,mode,applies_to,audience,live_commit,seen_commit,created_at,updated_at,origin) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15) ON CONFLICT(scope_id,repo) DO UPDATE SET path=excluded.path,ref=excluded.ref,rev=excluded.rev,policy=excluded.policy,mode=excluded.mode,applies_to=CASE WHEN sources.applies_to='\"all\"' OR excluded.applies_to='\"all\"' THEN '\"all\"' ELSE (SELECT json_group_array(value) FROM (SELECT value,MIN(ord) AS ord FROM (SELECT value,CAST(key AS INTEGER) AS ord FROM json_each(sources.applies_to) UNION ALL SELECT value,1000000+CAST(key AS INTEGER) AS ord FROM json_each(excluded.applies_to)) GROUP BY value ORDER BY ord)) END,audience=excluded.audience,seen_commit=excluded.seen_commit,updated_at=excluded.updated_at RETURNING id,created_at,applies_to,license,behind_by,behind_of,origin,auto_install")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.repo).bind(&x.path).bind(&x.reference).bind(&x.revision).bind(&x.policy).bind(&x.mode)
            .bind(x.applies_to.to_string()).bind(x.audience.to_string()).bind(&x.live_commit).bind(&x.seen_commit).bind(&now).bind(&now).bind(&x.origin).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        source_from(x, &row)
    }
    pub(super) async fn put_source_guarded(
        &self,
        x: &AgentSourceWrite,
        expect_rev: &str,
        expect_policy: &str,
    ) -> StoreResult<AgentSource> {
        let mut tx = self.db.write().await?;
        // The same fields as `put_source`'s update, only while the row serves `expect_rev`
        // under `expect_policy`: a revert, pin or poll meanwhile wins.
        let row = sqlx::query("UPDATE sources SET path=?3,ref=?4,rev=?5,policy=?6,mode=?7,applies_to=CASE WHEN sources.applies_to='\"all\"' OR ?8='\"all\"' THEN '\"all\"' ELSE (SELECT json_group_array(value) FROM (SELECT value,MIN(ord) AS ord FROM (SELECT value,CAST(key AS INTEGER) AS ord FROM json_each(sources.applies_to) UNION ALL SELECT value,1000000+CAST(key AS INTEGER) AS ord FROM json_each(?8)) GROUP BY value ORDER BY ord)) END,audience=?9,seen_commit=?10,updated_at=?11 WHERE scope_id=?1 AND id=?2 AND rev=?12 AND policy=?13 RETURNING id,created_at,applies_to,license,behind_by,behind_of,origin,auto_install")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.path).bind(&x.reference).bind(&x.revision).bind(&x.policy).bind(&x.mode)
            .bind(x.applies_to.to_string()).bind(x.audience.to_string()).bind(&x.seen_commit).bind(ts::enc(x.now)).bind(expect_rev).bind(expect_policy)
            .fetch_optional(&mut *tx).await?;
        let Some(row) = row else {
            return Err(StoreError::Conflict(format!(
                "{} changed meanwhile; refresh again",
                x.repo
            )));
        };
        tx.commit().await?;
        source_from(x, &row)
    }
    pub(super) async fn list_sources(&self) -> StoreResult<Vec<AgentSource>> {
        use sqlx::Row;
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT id,repo,path,ref,rev,policy,mode,applies_to,audience,live_commit,seen_commit,license,behind_by,behind_of,origin,auto_install,created_at,updated_at FROM sources WHERE scope_id=?1 ORDER BY repo").bind(self.db.scope()).fetch_all(&mut *conn).await?;
        rows.into_iter()
            .map(|r| {
                Ok(AgentSource {
                    id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    repo: r.try_get::<String, _>("repo")?,
                    path: r.try_get::<String, _>("path")?,
                    reference: r.try_get::<String, _>("ref")?,
                    revision: r.try_get::<String, _>("rev")?,
                    policy: r.try_get::<String, _>("policy")?,
                    mode: r.try_get::<String, _>("mode")?,
                    applies_to: serde_json::from_str(&r.try_get::<String, _>("applies_to")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    audience: serde_json::from_str(&r.try_get::<String, _>("audience")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    live_commit: r.try_get::<Option<String>, _>("live_commit")?,
                    seen_commit: r.try_get::<Option<String>, _>("seen_commit")?,
                    license: r.try_get("license")?,
                    behind_by: r.try_get("behind_by")?,
                    behind_of: r.try_get("behind_of")?,
                    origin: r.try_get("origin")?,
                    auto_install: r.try_get("auto_install")?,
                    created_at: ts::dec(&r.try_get::<String, _>("created_at")?)?,
                    updated_at: ts::dec(&r.try_get::<String, _>("updated_at")?)?,
                })
            })
            .collect()
    }
    pub(super) async fn set_source_facts(
        &self,
        id: Uuid,
        license: Option<&str>,
        behind: Option<(i64, &str)>,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE sources SET license=?3,behind_by=?4,behind_of=?5 WHERE scope_id=?1 AND id=?2",
        )
        .bind(self.db.scope())
        .bind(id.to_string())
        .bind(license)
        .bind(behind.map(|b| b.0))
        .bind(behind.map(|b| b.1))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn set_source_auto_install(&self, id: Uuid, on: bool) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // Turning it off needs no check; on only for a workspace source.
        let done = sqlx::query("UPDATE sources SET auto_install=?3 WHERE scope_id=?1 AND id=?2 AND (?3=0 OR applies_to='\"all\"')")
            .bind(self.db.scope()).bind(id.to_string()).bind(on)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }
    pub(super) async fn remove_source(&self, id: Uuid) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("DELETE FROM sources WHERE scope_id=?1 AND id=?2")
            .bind(self.db.scope())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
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
    pub(super) async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        self.write_config_snapshot(snapshot, replaces, supersede, changes, None, fence)
            .await
    }
    pub(super) async fn approve_pending_change(
        &self,
        id: Uuid,
        actor: &str,
        snapshot: &ConfigSnapshotWrite,
        replaces: Uuid,
    ) -> StoreResult<bool> {
        Ok(self
            .write_config_snapshot(snapshot, Some(replaces), None, &[], Some((id, actor)), None)
            .await?
            .is_some())
    }
    /// `apply_config_snapshot`, and with `approve` the open change it names approved in the
    /// same transaction (`NotFound` when it is not open).
    async fn write_config_snapshot(
        &self,
        snapshot: &ConfigSnapshotWrite,
        replaces: Option<uuid::Uuid>,
        supersede: Option<&str>,
        changes: &[PendingChangeWrite],
        approve: Option<(Uuid, &str)>,
        fence: Option<&str>,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        let x = snapshot;
        let mut tx = self.db.write().await?;
        // BEGIN IMMEDIATE holds the one write lock, so a re-bind cannot land before commit.
        if let Some(token) = fence {
            // A project's file is fenced by its sync row's lease, the workspace's by the binding's.
            let held: Option<i64> = match x.project_id {
                Some(p) => sqlx::query_scalar("SELECT 1 FROM effects_queue WHERE scope_id = ?1 AND kind = ?2 AND effect_key = ?3 AND lease_token = ?4 AND state = 'leased'")
                    .bind(self.db.scope()).bind(PROJECT_CONFIG_SYNC).bind(p.to_string()).bind(token)
                    .fetch_optional(&mut *tx).await?,
                None => sqlx::query_scalar(
                    "SELECT 1 FROM config_bindings WHERE scope_id = ?1 AND sync_lease = ?2",
                )
                .bind(self.db.scope())
                .bind(token)
                .fetch_optional(&mut *tx)
                .await?,
            };
            if held.is_none() {
                return Err(StoreError::NotFound(LEASE_LOST));
            }
        }
        if x.state == "applied" {
            // BEGIN IMMEDIATE holds the one write lock: the live row read here stays live.
            let live: Option<String> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id = ?1 AND state = 'applied' AND project_id IS ?2 AND path = ?3 ORDER BY created_at DESC, id DESC LIMIT 1")
                .bind(self.db.scope()).bind(x.project_id.map(|v| v.to_string())).bind(&x.path).fetch_optional(&mut *tx).await?;
            if live != replaces.map(|v| v.to_string()) {
                return Ok(None);
            }
        }
        if let Some((id, actor)) = approve {
            let r = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=?2,decided_at=?3 WHERE scope_id = ?1 AND id=?4 AND state='open'")
                .bind(self.db.scope()).bind(actor).bind(ts::enc(x.created_at)).bind(id.to_string()).execute(&mut *tx).await?;
            if r.rows_affected() != 1 {
                return Err(StoreError::NotFound("pending change"));
            }
        }
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(x.project_id.map(|v| v.to_string())).bind(x.source_id.map(|v| v.to_string()))
            .bind(&x.commit_sha).bind(&x.path).bind(&x.blob_sha).bind(x.parsed_json.as_ref().map(serde_json::Value::to_string))
            .bind(x.errors.to_string()).bind(&x.state).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        if let Some(blob) = &x.blob_sha {
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING")
                .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.path).bind(blob).execute(&mut *tx).await?;
        }
        if let Some(prefix) = supersede {
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=?2 WHERE scope_id = ?1 AND state='open' AND substr(subject,1,length(?3)) = ?3")
                .bind(self.db.scope()).bind(ts::enc(x.created_at)).bind(prefix).execute(&mut *tx).await?;
        }
        for c in changes {
            sqlx::query("INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'open',?8)")
                .bind(self.db.scope()).bind(c.id.to_string()).bind(&c.kind).bind(&c.subject).bind(c.from_value.as_ref().map(serde_json::Value::to_string)).bind(c.to_value.as_ref().map(serde_json::Value::to_string)).bind(c.snapshot_id.map(|v| v.to_string())).bind(ts::enc(c.created_at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(Some(ConfigSnapshot {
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
        }))
    }
    pub(super) async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        // The newest refused snapshot of each (project, path), unless a fetched file applied
        // after it (an approval's snapshot names its change as `source_id`, so it does not
        // count: the newer file is still refused).
        self.config_snapshots_where("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json AS parsed_json,errors AS errors,state,created_at FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = ?1 AND state = 'refused') r WHERE rn = 1 AND NOT EXISTS (SELECT 1 FROM config_snapshots a WHERE a.scope_id = ?1 AND a.state = 'applied' AND a.source_id IS NULL AND a.project_id IS r.project_id AND a.path = r.path AND (a.created_at > r.created_at OR (a.created_at = r.created_at AND a.id > r.id))) ORDER BY created_at")
            .await
    }
    pub(super) async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        self.config_snapshots_where("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json AS parsed_json,errors AS errors,state,created_at FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = ?1 AND state = 'applied') s WHERE rn = 1 ORDER BY created_at")
            .await
    }
    /// The snapshots `sql` (binding the scope as `?1`) selects.
    async fn config_snapshots_where(&self, sql: &'static str) -> StoreResult<Vec<ConfigSnapshot>> {
        use sqlx::Row;
        let rows = sqlx::query(sql)
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        let json = |s: Option<String>| -> StoreResult<Option<serde_json::Value>> {
            s.map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| StoreError::Corrupt(e.to_string()))
        };
        let id = |s: Option<String>| -> StoreResult<Option<Uuid>> {
            s.map(|s| Uuid::parse_str(&s).map_err(|e| StoreError::Corrupt(e.to_string())))
                .transpose()
        };
        rows.iter()
            .map(|r| {
                Ok(ConfigSnapshot {
                    id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    project_id: id(r.try_get("project_id")?)?,
                    source_id: id(r.try_get("source_id")?)?,
                    commit_sha: r.try_get("commit_sha")?,
                    path: r.try_get("path")?,
                    blob_sha: r.try_get("blob_sha")?,
                    parsed_json: json(r.try_get("parsed_json")?)?,
                    errors: json(Some(r.try_get("errors")?))?.unwrap_or_default(),
                    state: r.try_get("state")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
    }
    pub(super) async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT id,kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at FROM pending_changes WHERE scope_id = ?1 AND state = 'open' ORDER BY created_at, id")
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        let json = |s: Option<String>| -> StoreResult<Option<serde_json::Value>> {
            s.map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| StoreError::Corrupt(e.to_string()))
        };
        let id = |s: Option<String>| -> StoreResult<Option<Uuid>> {
            s.map(|s| Uuid::parse_str(&s).map_err(|e| StoreError::Corrupt(e.to_string())))
                .transpose()
        };
        rows.iter()
            .map(|r| {
                Ok(PendingChange {
                    id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    kind: r.try_get("kind")?,
                    subject: r.try_get("subject")?,
                    from_value: json(r.try_get("from_value")?)?,
                    to_value: json(r.try_get("to_value")?)?,
                    snapshot_id: id(r.try_get("snapshot_id")?)?,
                    state: r.try_get("state")?,
                    decided_by: r.try_get("decided_by")?,
                    decided_at: r
                        .try_get::<Option<String>, _>("decided_at")?
                        .map(|s| ts::dec(&s))
                        .transpose()?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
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
        Ok(self
            .replace_pending_change_tx(x, None)
            .await?
            .expect("an unguarded insert"))
    }
    pub(super) async fn replace_pending_change(
        &self,
        x: &PendingChangeWrite,
        replace: &PendingChangeReplace,
    ) -> StoreResult<Option<PendingChange>> {
        self.replace_pending_change_tx(x, Some(replace)).await
    }
    async fn replace_pending_change_tx(
        &self,
        x: &PendingChangeWrite,
        replace: Option<&PendingChangeReplace>,
    ) -> StoreResult<Option<PendingChange>> {
        let mut tx = self.db.write().await?;
        if let Some(r) = replace {
            // The guard first: a reader that saw an older source must not close the card of
            // the commit it serves now.
            let current =
                sqlx::query("UPDATE sources SET rev=rev WHERE scope_id=?1 AND id=?2 AND rev=?3")
                    .bind(self.db.scope())
                    .bind(r.source_id.to_string())
                    .bind(&r.expect_rev)
                    .execute(&mut *tx)
                    .await?;
            if current.rows_affected() == 0 {
                return Ok(None);
            }
            // substr, not LIKE: repository names contain `_`.
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=?2 WHERE scope_id=?1 AND kind=?3 AND state='open' AND subject<>?4 AND substr(subject,1,length(?5))=?5")
                .bind(self.db.scope()).bind(ts::enc(x.created_at)).bind(&x.kind).bind(&x.subject).bind(&r.prefix).execute(&mut *tx).await?;
        }
        // A replacement asks once: an open card for the same subject is kept, not doubled.
        let insert = if replace.is_some() {
            "INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) SELECT ?1,?2,?3,?4,?5,?6,?7,'open',?8 WHERE NOT EXISTS (SELECT 1 FROM pending_changes WHERE scope_id=?1 AND kind=?3 AND subject=?4 AND state='open')"
        } else {
            "INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'open',?8)"
        };
        let inserted = sqlx::query(insert)
            .bind(self.db.scope())
            .bind(x.id.to_string())
            .bind(&x.kind)
            .bind(&x.subject)
            .bind(x.from_value.as_ref().map(serde_json::Value::to_string))
            .bind(x.to_value.as_ref().map(|v| v.to_string()))
            .bind(x.snapshot_id.map(|v| v.to_string()))
            .bind(ts::enc(x.created_at))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if inserted.rows_affected() == 0 {
            return self.find_pending_change(&x.kind, &x.subject).await;
        }
        Ok(Some(PendingChange {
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
        }))
    }

    pub(super) async fn find_pending_change(
        &self,
        kind: &str,
        subject: &str,
    ) -> StoreResult<Option<PendingChange>> {
        use sqlx::Row;
        let mut conn = self.db.read().await?;
        let Some(r) = sqlx::query("SELECT id,kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at FROM pending_changes WHERE scope_id=?1 AND kind=?2 AND subject=?3 ORDER BY created_at DESC LIMIT 1")
            .bind(self.db.scope()).bind(kind).bind(subject).fetch_optional(&mut *conn).await? else { return Ok(None); };
        Ok(Some(PendingChange {
            id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            kind: r.try_get::<String, _>("kind")?,
            subject: r.try_get::<String, _>("subject")?,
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
            state: r.try_get::<String, _>("state")?,
            decided_by: r.try_get::<Option<String>, _>("decided_by")?,
            decided_at: r
                .try_get::<Option<String>, _>("decided_at")?
                .map(|s| ts::dec(&s))
                .transpose()?,
            created_at: ts::dec(&r.try_get::<String, _>("created_at")?)?,
        }))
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

    pub(super) async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: Uuid,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM pending_changes WHERE scope_id = ?1 AND id=?2 AND state='open'",
        )
        .bind(self.db.scope())
        .bind(review.pending_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if pending.as_deref() != Some("extension_enable") {
            return Err(StoreError::NotFound("pending extension config change"));
        }
        let snapshot = &review.snapshot;
        let live: Option<String> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id = ?1 AND state='applied' AND project_id IS ?2 AND path=?3 ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(self.db.scope()).bind(snapshot.project_id.map(|v| v.to_string())).bind(&snapshot.path).fetch_optional(&mut *tx).await?;
        if live != Some(replaces.to_string()) {
            return Err(StoreError::NotFound("active config snapshot"));
        }
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'applied',?10)")
            .bind(self.db.scope()).bind(snapshot.id.to_string()).bind(snapshot.project_id.map(|v|v.to_string())).bind(snapshot.source_id.map(|v|v.to_string())).bind(&snapshot.commit_sha).bind(&snapshot.path).bind(&snapshot.blob_sha).bind(snapshot.parsed_json.as_ref().map(serde_json::Value::to_string)).bind(snapshot.errors.to_string()).bind(ts::enc(snapshot.created_at)).execute(&mut *tx).await?;
        if let Some(blob) = &snapshot.blob_sha {
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING")
                .bind(self.db.scope()).bind(snapshot.id.to_string()).bind(&snapshot.path).bind(blob).execute(&mut *tx).await?;
        }
        for approval in &review.approvals {
            sqlx::query("INSERT INTO extension_approvals(scope_id,project_id,registry_id,name,version,checksum,permissions,mode,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10) ON CONFLICT(scope_id,project_id,registry_id,name,version) DO UPDATE SET checksum=excluded.checksum,permissions=excluded.permissions,mode=excluded.mode,state=excluded.state,updated_at=excluded.updated_at,tools_hash=CASE WHEN ?11 THEN NULL ELSE extension_approvals.tools_hash END")
                .bind(self.db.scope()).bind(approval.project_id.to_string()).bind(approval.registry_id.to_string()).bind(&approval.name).bind(&approval.version).bind(&approval.checksum).bind(approval.permissions.to_string()).bind(&approval.mode).bind(&approval.state).bind(ts::enc(review.now)).bind(approval.clears_pin).execute(&mut *tx).await?;
        }
        for audit in &review.audits {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
                .bind(self.db.scope()).bind(audit.id.to_string()).bind(audit.project_id.map(|v|v.to_string())).bind(audit.registry_id.map(|v|v.to_string())).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(ts::enc(audit.created_at)).execute(&mut *tx).await?;
        }
        let decided = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=?3,decided_at=?4 WHERE scope_id = ?1 AND id=?2 AND state='open'")
            .bind(self.db.scope()).bind(review.pending_id.to_string()).bind(&review.actor).bind(ts::enc(review.now)).execute(&mut *tx).await?.rows_affected();
        if decided != 1 {
            return Err(StoreError::NotFound("pending extension config change"));
        }
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn approve_registry_config_change(
        &self,
        review: &RegistryConfigReviewWrite,
    ) -> StoreResult<()> {
        use sqlx::Row;
        let mut tx = self.db.write().await?;
        let in_scope = self.db.scope();
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM pending_changes WHERE scope_id = ?1 AND id=?2 AND state='open'",
        )
        .bind(in_scope)
        .bind(review.pending_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if pending.as_deref() != Some("registry_subscription") {
            return Err(StoreError::NotFound("pending registry config change"));
        }
        let s = &review.snapshot;
        let live: Option<String> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id = ?1 AND state='applied' AND project_id IS ?2 AND path=?3 ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(in_scope).bind(s.project_id.map(|id| id.to_string())).bind(&s.path).fetch_optional(&mut *tx).await?;
        if live.as_deref() != Some(&review.replaces.to_string()) {
            return Err(StoreError::NotFound("active config snapshot"));
        }
        if !review.live_layers.is_empty() {
            let live: Vec<String> = sqlx::query_scalar("SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = ?1 AND state = 'applied') s WHERE rn = 1")
                .bind(in_scope).fetch_all(&mut *tx).await?;
            let mut live: Vec<Uuid> = live
                .iter()
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect();
            let mut read = review.live_layers.clone();
            live.sort();
            read.sort();
            if live != read {
                return Err(StoreError::NotFound("unchanged set of live config layers"));
            }
        }
        for read in &review.reads {
            let x = &read.registry;
            let existing: Option<String> = sqlx::query_scalar("SELECT id FROM extension_registries WHERE scope_id = ?1 AND forge=?2 AND host=?3 AND repo=?4")
                .bind(in_scope).bind(&x.forge).bind(&x.host).bind(&x.repo).fetch_optional(&mut *tx).await?;
            let id = existing.unwrap_or_else(|| x.id.to_string());
            let mut changed = Vec::new();
            for row in sqlx::query("SELECT parsed_json FROM config_snapshots WHERE scope_id = ?1 AND source_id=?2 AND state='valid' ORDER BY created_at DESC,id DESC LIMIT ?3")
                .bind(in_scope).bind(&id).bind(i64::from(read.history)).fetch_all(&mut *tx).await? {
                if let Some(raw) = row.try_get::<Option<String>, _>("parsed_json")? && let Ok(old) = serde_json::from_str(&raw) { checksums_changed(&old, &read.parsed_json, &mut changed); }
            }
            if !changed.is_empty() {
                return Err(StoreError::Conflict("registry checksum changed".into()));
            }
            let now = ts::enc(x.now);
            sqlx::query("INSERT OR IGNORE INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(?1,?2,?3,?4,?5)").bind(in_scope).bind(&read.blob.sha).bind(&read.blob.content).bind(read.blob.content.len() as i64).bind(&now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,NULL,?3,?4,?5,?6,?7,'[]','valid',?8)").bind(in_scope).bind(read.snapshot_id.to_string()).bind(&id).bind(&x.commit_sha).bind(&read.path).bind(&read.blob.sha).bind(read.parsed_json.to_string()).bind(&now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4)").bind(in_scope).bind(read.snapshot_id.to_string()).bind(&read.path).bind(&read.blob.sha).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(?1,?2,?3,?4,?5,?6,'active',?7,?7,?8) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state='active',updated_at=excluded.updated_at,rev=excluded.rev").bind(in_scope).bind(&id).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&now).bind(&x.rev).execute(&mut *tx).await?;
        }
        for id in &review.removals {
            sqlx::query("UPDATE extension_registries SET state='removed',updated_at=?3 WHERE scope_id = ?1 AND id=?2 AND state <> 'removed'").bind(in_scope).bind(id.to_string()).bind(ts::enc(review.now)).execute(&mut *tx).await?;
        }
        let now = ts::enc(s.created_at);
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'applied',?10)").bind(in_scope).bind(s.id.to_string()).bind(s.project_id.map(|id| id.to_string())).bind(s.source_id.map(|id| id.to_string())).bind(&s.commit_sha).bind(&s.path).bind(&s.blob_sha).bind(s.parsed_json.as_ref().map(serde_json::Value::to_string)).bind(s.errors.to_string()).bind(&now).execute(&mut *tx).await?;
        if let Some(blob) = &s.blob_sha {
            sqlx::query("INSERT OR IGNORE INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4)").bind(in_scope).bind(s.id.to_string()).bind(&s.path).bind(blob).execute(&mut *tx).await?;
        }
        for audit in &review.audits {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)").bind(in_scope).bind(audit.id.to_string()).bind(audit.project_id.map(|id| id.to_string())).bind(audit.registry_id.map(|id| id.to_string())).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(ts::enc(audit.created_at)).execute(&mut *tx).await?;
        }
        let done = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=?3,decided_at=?4 WHERE scope_id = ?1 AND id=?2 AND state='open'").bind(in_scope).bind(review.pending_id.to_string()).bind(&review.actor).bind(ts::enc(review.now)).execute(&mut *tx).await?.rows_affected();
        if done != 1 {
            return Err(StoreError::NotFound("pending registry config change"));
        }
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        let row = sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state=excluded.state,updated_at=excluded.updated_at,rev=excluded.rev RETURNING id,created_at")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&x.state).bind(&now).bind(&now).bind(&x.rev).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        use sqlx::Row;
        Ok(ExtensionRegistry {
            id: Uuid::parse_str(&row.try_get::<String, _>("id")?)
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            forge: x.forge.clone(),
            host: x.host.clone(),
            repo: x.repo.clone(),
            commit_sha: x.commit_sha.clone(),
            rev: x.rev.clone(),
            state: x.state.clone(),
            created_at: ts::dec(row.try_get("created_at")?)?,
            updated_at: x.now,
        })
    }
    pub(super) async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        use sqlx::Row;
        sqlx::query("SELECT id,forge,host,repo,commit_sha,rev,state,created_at,updated_at FROM extension_registries WHERE scope_id = ?1 ORDER BY created_at, id")
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|r| {
                Ok(ExtensionRegistry {
                    id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                    forge: r.try_get("forge")?,
                    host: r.try_get("host")?,
                    repo: r.try_get("repo")?,
                    commit_sha: r.try_get("commit_sha")?,
                    rev: r.try_get("rev")?,
                    state: r.try_get("state")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                    updated_at: ts::dec(r.try_get("updated_at")?)?,
                })
            })
            .collect()
    }
    pub(super) async fn latest_config_snapshot(
        &self,
        source_id: Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        sqlx::query("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at FROM config_snapshots WHERE scope_id = ?1 AND source_id = ?2 AND commit_sha = ?3 AND state = 'valid' ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(self.db.scope())
            .bind(source_id.to_string())
            .bind(commit_sha)
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .map(|r| snapshot_of(&r))
            .transpose()
    }
    pub(super) async fn registry_entry_read(
        &self,
        source_id: Uuid,
        name: &str,
        version: &str,
        checksum: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        sqlx::query("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at FROM config_snapshots c WHERE scope_id = ?1 AND source_id = ?2 AND state = 'valid' AND EXISTS (SELECT 1 FROM json_each(c.parsed_json, '$.entries') e WHERE json_extract(e.value, '$.name') = ?3 AND json_extract(e.value, '$.version') = ?4 AND json_extract(e.value, '$.checksum') = ?5) ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(self.db.scope())
            .bind(source_id.to_string())
            .bind(name)
            .bind(version)
            .bind(checksum)
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .map(|r| snapshot_of(&r))
            .transpose()
    }
    pub(super) async fn publish_registry_read(
        &self,
        w: &RegistryReadWrite,
    ) -> StoreResult<RegistryReadOutcome> {
        use sqlx::Row;
        let x = &w.registry;
        // The write transaction is exclusive, so reads of one registry are serialised.
        let mut tx = self.db.write().await?;
        let existing = sqlx::query("SELECT id,state FROM extension_registries WHERE scope_id = ?1 AND forge=?2 AND host=?3 AND repo=?4")
            .bind(self.db.scope()).bind(&x.forge).bind(&x.host).bind(&x.repo)
            .fetch_optional(&mut *tx).await?
            .map(|r| Ok::<_, StoreError>((r.try_get::<String, _>("id")?, r.try_get::<String, _>("state")?)))
            .transpose()?;
        if w.refresh && existing.as_ref().is_none_or(|(_, s)| s == "removed") {
            return Ok(RegistryReadOutcome::NotFound);
        }
        let id = match &existing {
            Some((id, _)) => id.clone(),
            None => x.id.to_string(),
        };
        let mut changed = Vec::new();
        for r in sqlx::query("SELECT parsed_json FROM config_snapshots WHERE scope_id = ?1 AND source_id = ?2 AND state = 'valid' ORDER BY created_at DESC, id DESC LIMIT ?3")
            .bind(self.db.scope()).bind(&id).bind(i64::from(w.history))
            .fetch_all(&mut *tx).await?
        {
            let earlier: Option<String> = r.try_get("parsed_json")?;
            if let Some(earlier) = earlier.and_then(|s| serde_json::from_str(&s).ok()) {
                checksums_changed(&earlier, &w.parsed_json, &mut changed);
            }
        }
        if !changed.is_empty() {
            return Ok(RegistryReadOutcome::ChecksumChanged(changed));
        }
        let now = ts::enc(x.now);
        sqlx::query("INSERT OR IGNORE INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(?1,?2,?3,?4,?5)")
            .bind(self.db.scope()).bind(&w.blob.sha).bind(&w.blob.content).bind(w.blob.content.len() as i64).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,NULL,?3,?4,?5,?6,?7,'[]','valid',?8)")
            .bind(self.db.scope()).bind(w.snapshot_id.to_string()).bind(&id).bind(&x.commit_sha).bind(&w.path).bind(&w.blob.sha).bind(w.parsed_json.to_string()).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4)",
        )
        .bind(self.db.scope())
        .bind(w.snapshot_id.to_string())
        .bind(&w.path)
        .bind(&w.blob.sha)
        .execute(&mut *tx)
        .await?;
        let r = if w.refresh {
            // The write transaction already excludes a remove; guarded all the same.
            match sqlx::query("UPDATE extension_registries SET commit_sha=?3,updated_at=?4 WHERE scope_id = ?1 AND id=?2 AND state <> 'removed' AND rev IS ?5 RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at")
                .bind(self.db.scope()).bind(&id).bind(&x.commit_sha).bind(&now).bind(&x.rev)
                .fetch_optional(&mut *tx).await?
            {
                Some(r) => r,
                None if existing.as_ref().is_some_and(|(_, s)| s != "removed") => {
                    return Ok(RegistryReadOutcome::Superseded);
                }
                None => return Ok(RegistryReadOutcome::NotFound),
            }
        } else {
            sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8,?9) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state=excluded.state,updated_at=excluded.updated_at,rev=excluded.rev RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at")
                .bind(self.db.scope()).bind(&id).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&x.state).bind(&now).bind(&x.rev)
                .fetch_one(&mut *tx).await?
        };
        tx.commit().await?;
        Ok(RegistryReadOutcome::Published(ExtensionRegistry {
            id: Uuid::parse_str(&r.try_get::<String, _>("id")?)
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo: r.try_get("repo")?,
            commit_sha: r.try_get("commit_sha")?,
            rev: r.try_get("rev")?,
            state: r.try_get("state")?,
            created_at: ts::dec(r.try_get("created_at")?)?,
            updated_at: ts::dec(r.try_get("updated_at")?)?,
        }))
    }
    pub(super) async fn update_extension_registry(
        &self,
        id: Uuid,
        commit_sha: Option<&str>,
        state: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<ExtensionRegistry>> {
        use sqlx::Row;
        let mut tx = self.db.write().await?;
        let r = sqlx::query("UPDATE extension_registries SET commit_sha=COALESCE(?3,commit_sha),state=COALESCE(?4,state),updated_at=?5 WHERE scope_id = ?1 AND id=?2 AND state <> 'removed' RETURNING forge,host,repo,commit_sha,rev,state,created_at")
            .bind(self.db.scope()).bind(id.to_string()).bind(commit_sha).bind(state).bind(ts::enc(now))
            .fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let Some(r) = r else { return Ok(None) };
        Ok(Some(ExtensionRegistry {
            id,
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo: r.try_get("repo")?,
            commit_sha: r.try_get("commit_sha")?,
            rev: r.try_get("rev")?,
            state: r.try_get("state")?,
            created_at: ts::dec(r.try_get("created_at")?)?,
            updated_at: now,
        }))
    }
    pub(super) async fn put_config_binding(
        &self,
        x: &ConfigBindingWrite,
    ) -> StoreResult<ConfigBinding> {
        let mut tx = self.db.write().await?;
        // Another repo or branch starts afresh; the same one keeps its sync state.
        let row = sqlx::query("INSERT INTO config_bindings(scope_id,repo_id,repo,branch,trust_merges,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6) ON CONFLICT(scope_id) DO UPDATE SET pending_commit=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.pending_commit END,synced_commit=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.synced_commit END,last_error=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.last_error END,synced_at=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.synced_at END,repo_id=excluded.repo_id,repo=excluded.repo,branch=excluded.branch,trust_merges=excluded.trust_merges,updated_at=excluded.updated_at,sync_lease=NULL,sync_lease_until=NULL RETURNING repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,sync_lease")
            .bind(self.db.scope()).bind(x.repo_id).bind(&x.repo).bind(&x.branch).bind(x.trust_merges).bind(ts::enc(x.now))
            .fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(?1,?2,'config_sync','binding','config_binding',10,?3,?3,?3) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET state='pending',attempts=0,next_attempt_at=excluded.next_attempt_at,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=excluded.updated_at")
            .bind(self.db.scope()).bind(uuid::Uuid::new_v4().to_string()).bind(ts::enc(x.now))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        binding_of(&row)
    }
    pub(super) async fn get_config_binding(&self) -> StoreResult<Option<ConfigBinding>> {
        sqlx::query("SELECT repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,sync_lease FROM config_bindings WHERE scope_id = ?1")
        .bind(self.db.scope())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .map(|r| binding_of(&r))
        .transpose()
    }
    pub(super) async fn queue_config_sync(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE config_bindings SET pending_commit=?4,updated_at=?5 WHERE scope_id = ?1 AND lower(repo) = lower(?2) AND branch = ?3")
            .bind(self.db.scope()).bind(repo).bind(branch).bind(commit).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if n > 0 {
            let id = uuid::Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(?1,?2,'config_sync','binding','config_binding',10,?3,?3,?3) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET state=CASE WHEN effects_queue.state='leased' THEN 'leased' ELSE 'pending' END,attempts=CASE WHEN effects_queue.state='leased' THEN effects_queue.attempts ELSE 0 END,next_attempt_at=CASE WHEN effects_queue.state='leased' THEN effects_queue.next_attempt_at ELSE excluded.next_attempt_at END,updated_at=excluded.updated_at")
                .bind(self.db.scope()).bind(id).bind(ts::enc(now)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(n > 0)
    }
    pub(super) async fn claim_config_sync(
        &self,
        token: &str,
        until: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<Option<ConfigBinding>> {
        let mut tx = self.db.write().await?;
        let qtoken = uuid::Uuid::new_v4().to_string();
        sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=?2,updated_at=?2 WHERE scope_id=?1 AND kind='config_sync' AND effect_key='binding' AND state='done' AND EXISTS (SELECT 1 FROM config_bindings b WHERE b.scope_id=?1 AND (b.sync_lease_until IS NULL OR b.sync_lease_until<=?2))")
            .bind(self.db.scope()).bind(ts::enc(now)).execute(&mut *tx).await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?2 WHERE scope_id=?1 AND kind='config_sync' AND state='leased' AND lease_until<=?2 AND attempts>=max_attempts")
            .bind(self.db.scope()).bind(ts::enc(now)).execute(&mut *tx).await?;
        sqlx::query("UPDATE config_bindings SET sync_lease=NULL,sync_lease_until=NULL WHERE scope_id=?1 AND sync_lease_until<=?2 AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id=?1 AND q.scope_id=config_bindings.scope_id AND q.kind='config_sync' AND q.effect_key='binding' AND q.state='dead')")
            .bind(self.db.scope()).bind(ts::enc(now)).execute(&mut *tx).await?;
        let row = sqlx::query("UPDATE config_bindings SET sync_lease=?4,sync_lease_until=?2 WHERE scope_id = ?1 AND (sync_lease_until IS NULL OR sync_lease_until <= ?3) AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id=?1 AND q.scope_id=config_bindings.scope_id AND q.kind='config_sync' AND q.effect_key='binding' AND q.state IN ('pending','leased') AND q.next_attempt_at<=?3 AND (q.lease_until IS NULL OR q.lease_until<=?3) AND q.attempts<q.max_attempts)")
            .bind(self.db.scope()).bind(ts::enc(until)).bind(ts::enc(now)).bind(token)
            .execute(&mut *tx).await?;
        let row = if row.rows_affected() > 0 {
            let claimed = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?2,lease_until=?3,updated_at=?4 WHERE scope_id=?1 AND kind='config_sync' AND effect_key='binding' AND (lease_until IS NULL OR lease_until<=?4) AND attempts<max_attempts")
                .bind(self.db.scope()).bind(qtoken).bind(ts::enc(until)).bind(ts::enc(now)).execute(&mut *tx).await?;
            if claimed.rows_affected() == 0 {
                tx.rollback().await?;
                return Ok(None);
            }
            sqlx::query("SELECT repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,sync_lease FROM config_bindings WHERE scope_id=?1 AND sync_lease=?2")
                .bind(self.db.scope()).bind(token).fetch_optional(&mut *tx).await?
        } else {
            None
        };
        tx.commit().await?;
        row.map(|r| binding_of(&r)).transpose()
    }
    pub(super) async fn finish_config_sync(
        &self,
        token: &str,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE config_bindings SET pending_commit=CASE WHEN pending_commit IS ?3 THEN NULL ELSE pending_commit END,synced_commit=COALESCE(?4,synced_commit),last_error=?5,synced_at=CASE WHEN ?4 IS NULL THEN synced_at ELSE ?6 END,sync_lease=NULL,sync_lease_until=NULL WHERE scope_id = ?1 AND sync_lease = ?2")
            .bind(self.db.scope()).bind(token).bind(seen).bind(synced).bind(error).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if n > 0 {
            let queue = sqlx::query("SELECT id,attempts,max_attempts FROM effects_queue WHERE scope_id=?1 AND kind='config_sync' AND effect_key='binding' AND state='leased'")
                .bind(self.db.scope()).fetch_optional(&mut *tx).await?;
            if let Some(queue) = queue {
                let id: String = queue.try_get("id")?;
                let attempts: i64 = queue.try_get("attempts")?;
                let max_attempts: i64 = queue.try_get("max_attempts")?;
                let latest: Option<String> = sqlx::query_scalar(
                    "SELECT pending_commit FROM config_bindings WHERE scope_id=?1",
                )
                .bind(self.db.scope())
                .fetch_one(&mut *tx)
                .await?;
                let newer_push = latest.is_some() && latest.as_deref() != seen;
                let dead = error.is_some() && attempts >= max_attempts && !newer_push;
                let next = if newer_push || error.is_none() || dead {
                    now
                } else {
                    now + crate::service::effects::EffectsService::backoff(attempts)
                };
                let state = if dead {
                    "dead"
                } else if error.is_some() || newer_push {
                    "pending"
                } else {
                    "done"
                };
                let reset_attempts = newer_push;
                sqlx::query("UPDATE effects_queue SET state=?3,lease_token=NULL,lease_until=NULL,next_attempt_at=?4,attempts=CASE WHEN ?5 THEN 0 ELSE attempts END,last_error_class=?6,updated_at=?7 WHERE scope_id=?1 AND id=?2 AND state='leased'")
                    .bind(self.db.scope()).bind(id).bind(state)
                    .bind(ts::enc(next)).bind(reset_attempts).bind(error.map(|_| "config_sync")).bind(ts::enc(now))
                    .execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(n > 0)
    }
    pub(super) async fn put_extension_approval(
        &self,
        x: &ExtensionApprovalWrite,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        sqlx::query("INSERT INTO extension_approvals(scope_id,project_id,registry_id,name,version,checksum,permissions,mode,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(scope_id,project_id,registry_id,name,version) DO UPDATE SET checksum=excluded.checksum,permissions=excluded.permissions,mode=excluded.mode,state=excluded.state,updated_at=excluded.updated_at,tools_hash=CASE WHEN ?12 THEN NULL ELSE extension_approvals.tools_hash END")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(&x.version).bind(&x.checksum).bind(x.permissions.to_string()).bind(&x.mode).bind(&x.state).bind(&now).bind(now).bind(x.clears_pin).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn extension_approvals(
        &self,
        project_id: Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        sqlx::query("SELECT project_id,registry_id,name,version,checksum,permissions,mode,state,updated_at,tools_hash FROM extension_approvals WHERE scope_id = ?1 AND project_id=?2 ORDER BY registry_id,name,version")
            .bind(self.db.scope()).bind(project_id.to_string())
            .fetch_all(&mut *self.db.read().await?).await?.iter().map(approval_of).collect()
    }
    pub(super) async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        sqlx::query("SELECT project_id,registry_id,name,version,checksum,permissions,mode,state,updated_at,tools_hash FROM extension_approvals WHERE scope_id = ?1 ORDER BY project_id,registry_id,name,version")
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?).await?.iter().map(approval_of).collect()
    }
    pub(super) async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        sqlx::query("SELECT e.project_id,e.registry_id,e.name,e.cursor_seq,e.failures,e.next_attempt_at,e.last_error,e.last_delivered_at,e.lease_holder,q.lease_token,e.lease_until,e.start_after,e.created_at,e.updated_at FROM event_sinks e LEFT JOIN effects_queue q ON q.scope_id=?1 AND q.scope_id=e.scope_id AND q.kind='event_sink' AND q.effect_key=e.project_id || ':' || e.registry_id || ':' || e.name WHERE e.scope_id=?1 ORDER BY e.project_id,e.registry_id,e.name")
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?).await?.iter().map(sink_of).collect()
    }
    pub(super) async fn claim_event_sink(
        &self,
        x: &EventSinkClaim,
    ) -> StoreResult<Option<EventSink>> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        let effect_key = format!("{}:{}:{}", x.project_id, x.registry_id, x.name);
        sqlx::query("INSERT INTO event_sinks(scope_id,project_id,registry_id,name,cursor_seq,start_after,created_at,updated_at) VALUES(?1,?2,?3,?4,COALESCE((SELECT MIN(seq) FROM outbox WHERE scope_id = ?1 AND created_at >= ?5) - 1,(SELECT COALESCE(MAX(seq),0) FROM outbox WHERE scope_id = ?1)),?5,?6,?6) ON CONFLICT(scope_id,project_id,registry_id,name) DO NOTHING")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(ts::enc(x.start_after)).bind(&now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT OR IGNORE INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,created_at,updated_at) SELECT scope_id,?5,'event_sink',?6,'event_sink:' || ?6,'pending',failures,10,COALESCE(next_attempt_at,?7),created_at,?7 FROM event_sinks WHERE scope_id=?1 AND project_id=?2 AND registry_id=?3 AND name=?4")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(uuid::Uuid::now_v7().to_string()).bind(&effect_key).bind(&now).execute(&mut *tx).await?;
        // Keep the last claim time in updated_at as the approval freshness boundary. An
        // explicit approval written while the lease was active must still reopen this row.
        sqlx::query("UPDATE effects_queue SET state='dead',attempts=max_attempts,lease_token=NULL,lease_until=NULL,last_error_class=COALESCE(last_error_class,'lease_expired') WHERE scope_id=?1 AND kind='event_sink' AND effect_key=?2 AND state='leased' AND lease_until<=?3 AND attempts>=max_attempts")
            .bind(self.db.scope()).bind(&effect_key).bind(&now).execute(&mut *tx).await?;
        sqlx::query("UPDATE event_sinks SET lease_holder=NULL,lease_until=NULL,updated_at=?4 WHERE scope_id=?1 AND project_id=?2 AND registry_id=?3 AND name=?5 AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id=?1 AND q.scope_id=event_sinks.scope_id AND q.kind='event_sink' AND q.effect_key=?6 AND q.state='dead')")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&now).bind(&x.name).bind(&effect_key).execute(&mut *tx).await?;
        // Reapproval is the only path that calls this for a stopped sink; it reopens the
        // shared dead letter at the same event cursor. Polling an enabled sink cannot bypass
        // the attempt cap after a worker crash because its approval predates the dead row.
        let reopened = sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=?3,last_error_class=NULL,updated_at=?3 WHERE scope_id=?1 AND kind='event_sink' AND effect_key=?2 AND state='dead' AND EXISTS (SELECT 1 FROM event_sinks e JOIN extension_approvals a ON a.scope_id=?1 AND a.scope_id=e.scope_id AND a.project_id=e.project_id AND a.registry_id=e.registry_id AND a.name=e.name WHERE e.scope_id=?1 AND e.project_id=?4 AND e.registry_id=?5 AND e.name=?6 AND a.state='enabled' AND a.updated_at>effects_queue.updated_at)")
            .bind(self.db.scope()).bind(&effect_key).bind(&now).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).execute(&mut *tx).await?.rows_affected();
        if reopened > 0 {
            sqlx::query("UPDATE event_sinks SET failures=0,next_attempt_at=NULL,last_error=NULL,updated_at=?4 WHERE scope_id=?1 AND project_id=?2 AND registry_id=?3 AND name=?5")
                .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&now).bind(&x.name).execute(&mut *tx).await?;
        }
        let token = uuid::Uuid::now_v7();
        let claimed = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?3,lease_until=?4,updated_at=?5 WHERE scope_id=?1 AND kind='event_sink' AND effect_key=?2 AND state IN ('pending','leased') AND (lease_until IS NULL OR lease_until<=?5) AND next_attempt_at<=?5 AND attempts<max_attempts")
            .bind(self.db.scope()).bind(&effect_key).bind(token.to_string()).bind(ts::enc(x.until)).bind(&now).execute(&mut *tx).await?.rows_affected();
        if claimed == 0 {
            tx.commit().await?;
            return Ok(None);
        }
        let n = sqlx::query("UPDATE event_sinks SET lease_holder=?5,lease_until=?6 WHERE scope_id=?1 AND project_id=?2 AND registry_id=?3 AND name=?4")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(&x.holder).bind(ts::enc(x.until)).execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Err(StoreError::Corrupt(
                "claimed event sink has no cursor row".into(),
            ));
        }
        let row = sqlx::query("SELECT e.project_id,e.registry_id,e.name,e.cursor_seq,e.failures,e.next_attempt_at,e.last_error,e.last_delivered_at,e.lease_holder,q.lease_token,e.lease_until,e.start_after,e.created_at,e.updated_at FROM event_sinks e JOIN effects_queue q ON q.scope_id=?1 AND q.scope_id=e.scope_id AND q.kind='event_sink' AND q.effect_key=?5 WHERE e.scope_id=?1 AND e.project_id=?2 AND e.registry_id=?3 AND e.name=?4")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(&effect_key).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        row.map(|r| sink_of(&r)).transpose()
    }
    pub(super) async fn settle_event_sink(&self, x: &EventSinkSettle) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        let effect_key = format!("{}:{}:{}", x.project_id, x.registry_id, x.name);
        let q = if x.stop.is_some() {
            sqlx::query("UPDATE effects_queue SET state='dead',attempts=max_attempts,lease_token=NULL,lease_until=NULL,last_error_class=COALESCE(?4,last_error_class),updated_at=?5 WHERE scope_id=?1 AND kind='event_sink' AND effect_key=?2 AND state='leased' AND lease_token=?3 AND lease_until>?5")
                .bind(self.db.scope()).bind(&effect_key).bind(x.lease_token.to_string()).bind(&x.last_error).bind(&now).execute(&mut *tx).await?.rows_affected()
        } else {
            sqlx::query("UPDATE effects_queue SET state='pending',attempts=?4,next_attempt_at=COALESCE(?5,next_attempt_at),lease_token=NULL,lease_until=NULL,last_error_class=?6,updated_at=?7 WHERE scope_id=?1 AND kind='event_sink' AND effect_key=?2 AND state='leased' AND lease_token=?3 AND lease_until>?7")
                .bind(self.db.scope()).bind(&effect_key).bind(x.lease_token.to_string()).bind(x.failures).bind(x.next_attempt_at.map(ts::enc).or(Some(now.clone()))).bind(&x.last_error).bind(&now).execute(&mut *tx).await?.rows_affected()
        };
        if q == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let n = sqlx::query("UPDATE event_sinks SET cursor_seq=?6,failures=?7,next_attempt_at=?8,last_error=?9,last_delivered_at=COALESCE(?10,last_delivered_at),lease_holder=NULL,lease_until=NULL,updated_at=?11 WHERE scope_id = ?1 AND project_id=?2 AND registry_id=?3 AND name=?4 AND lease_holder=?5")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(&x.holder)
            .bind(x.cursor_seq).bind(x.failures).bind(x.next_attempt_at.map(ts::enc)).bind(&x.last_error).bind(x.delivered_at.map(ts::enc)).bind(&now)
            .execute(&mut *tx).await?.rows_affected();
        if n == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some((version, checksum)) = &x.stop {
            sqlx::query("UPDATE extension_approvals SET state='stopped',updated_at=?7 WHERE scope_id = ?1 AND project_id=?2 AND registry_id=?3 AND name=?4 AND version=?5 AND checksum=?6 AND state='enabled'")
                .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(version).bind(checksum).bind(&now)
                .execute(&mut *tx).await?;
        }
        if let Some(a) = &x.audit {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
                .bind(self.db.scope()).bind(a.id.to_string()).bind(a.project_id.map(|v|v.to_string())).bind(a.registry_id.map(|v|v.to_string())).bind(&a.extension_name).bind(&a.action).bind(&a.outcome).bind(&a.actor).bind(ts::enc(a.created_at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
    pub(super) async fn set_registry_secret(
        &self,
        id: Uuid,
        sealed: &[u8],
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE extension_registries SET signing_secret=?3, updated_at=?4 WHERE scope_id = ?1 AND id=?2 AND state <> 'removed'")
            .bind(self.db.scope()).bind(id.to_string()).bind(sealed).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n > 0)
    }
    pub(super) async fn registry_secret(&self, id: Uuid) -> StoreResult<Option<Vec<u8>>> {
        let v: Option<Option<Vec<u8>>> = sqlx::query_scalar(
            "SELECT signing_secret FROM extension_registries WHERE scope_id = ?1 AND id=?2",
        )
        .bind(self.db.scope())
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        Ok(v.flatten())
    }
    pub(super) async fn pin_extension_tools(
        &self,
        key: &ExtensionKey,
        tools_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        let mut tx = self.db.write().await?;
        // One statement: the old row's values decide, so a race has one outcome.
        let state: Option<String> = sqlx::query_scalar("UPDATE extension_approvals SET tools_hash=COALESCE(tools_hash,?7), state=CASE WHEN tools_hash IS NULL OR tools_hash=?7 THEN state ELSE 'stopped' END, updated_at=?8 WHERE scope_id = ?1 AND project_id=?2 AND registry_id=?3 AND name=?4 AND version=?5 AND checksum=?6 AND state='enabled' RETURNING state")
            .bind(self.db.scope()).bind(key.project_id.to_string()).bind(key.registry_id.to_string()).bind(&key.name).bind(&key.version).bind(&key.checksum).bind(tools_hash).bind(ts::enc(now)).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(state)
    }
    pub(super) async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(x.project_id.map(|v|v.to_string())).bind(x.registry_id.map(|v|v.to_string())).bind(&x.extension_name).bind(&x.action).bind(&x.outcome).bind(&x.actor).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        use sqlx::Row;
        sqlx::query("SELECT id,project_id,registry_id,extension_name,action,outcome,actor,created_at FROM extension_audit WHERE scope_id = ?1 ORDER BY created_at DESC,id DESC LIMIT ?2")
            .bind(self.db.scope()).bind(limit.min(500) as i64).fetch_all(&mut *self.db.read().await?).await?.iter().map(|r| {
                let uuid = |v: Option<String>| v.map(|s| Uuid::parse_str(&s).map_err(|e| StoreError::Corrupt(e.to_string()))).transpose();
                Ok(ExtensionAudit { id: uuid(Some(r.try_get("id")?))?.ok_or_else(|| StoreError::Corrupt("audit id".into()))?, project_id: uuid(r.try_get("project_id")?)?, registry_id: uuid(r.try_get("registry_id")?)?, extension_name: r.try_get("extension_name")?, action: r.try_get("action")?, outcome: r.try_get("outcome")?, actor: r.try_get("actor")?, created_at: ts::dec(r.try_get("created_at")?)? })
            }).collect()
    }
}

fn approval_of(r: &sqlx::sqlite::SqliteRow) -> StoreResult<ExtensionApproval> {
    use sqlx::Row;
    let uuid = |k: &str| -> StoreResult<Uuid> {
        Uuid::parse_str(&r.try_get::<String, _>(k)?).map_err(|e| StoreError::Corrupt(e.to_string()))
    };
    Ok(ExtensionApproval {
        project_id: uuid("project_id")?,
        registry_id: uuid("registry_id")?,
        name: r.try_get("name")?,
        version: r.try_get("version")?,
        checksum: r.try_get("checksum")?,
        permissions: serde_json::from_str(&r.try_get::<String, _>("permissions")?)
            .map_err(|e| StoreError::Corrupt(e.to_string()))?,
        mode: r.try_get("mode")?,
        state: r.try_get("state")?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
        tools_hash: r.try_get("tools_hash")?,
    })
}

fn sink_of(r: &sqlx::sqlite::SqliteRow) -> StoreResult<EventSink> {
    use sqlx::Row;
    let uuid = |k: &str| -> StoreResult<Uuid> {
        Uuid::parse_str(&r.try_get::<String, _>(k)?).map_err(|e| StoreError::Corrupt(e.to_string()))
    };
    let at = |k: &str| -> StoreResult<Option<time::OffsetDateTime>> {
        r.try_get::<Option<String>, _>(k)?
            .map(|s| ts::dec(&s))
            .transpose()
    };
    Ok(EventSink {
        project_id: uuid("project_id")?,
        registry_id: uuid("registry_id")?,
        name: r.try_get("name")?,
        cursor_seq: r.try_get("cursor_seq")?,
        failures: r.try_get("failures")?,
        next_attempt_at: at("next_attempt_at")?,
        last_error: r.try_get("last_error")?,
        last_delivered_at: at("last_delivered_at")?,
        lease_holder: r.try_get("lease_holder")?,
        lease_token: r
            .try_get::<Option<String>, _>("lease_token")?
            .map(|value| Uuid::parse_str(&value))
            .transpose()
            .map_err(|e| StoreError::Corrupt(e.to_string()))?,
        lease_until: at("lease_until")?,
        start_after: at("start_after")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn snapshot_of(r: &sqlx::sqlite::SqliteRow) -> StoreResult<ConfigSnapshot> {
    use sqlx::Row;
    let json = |v: Option<String>| -> StoreResult<Option<serde_json::Value>> {
        v.map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| StoreError::Corrupt(e.to_string()))
    };
    let uuid = |v: Option<String>| -> StoreResult<Option<Uuid>> {
        v.map(|s| Uuid::parse_str(&s))
            .transpose()
            .map_err(|e| StoreError::Corrupt(e.to_string()))
    };
    Ok(ConfigSnapshot {
        id: uuid(r.try_get("id")?)?.ok_or(StoreError::Corrupt("snapshot id".into()))?,
        project_id: uuid(r.try_get("project_id")?)?,
        source_id: uuid(r.try_get("source_id")?)?,
        commit_sha: r.try_get("commit_sha")?,
        path: r.try_get("path")?,
        blob_sha: r.try_get("blob_sha")?,
        parsed_json: json(r.try_get("parsed_json")?)?,
        errors: json(r.try_get("errors")?)?.unwrap_or_default(),
        state: r.try_get("state")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
    })
}

fn binding_of(r: &sqlx::sqlite::SqliteRow) -> StoreResult<ConfigBinding> {
    use sqlx::Row;
    Ok(ConfigBinding {
        repo_id: r.try_get("repo_id")?,
        repo: r.try_get("repo")?,
        branch: r.try_get("branch")?,
        trust_merges: r.try_get("trust_merges")?,
        pending_commit: r.try_get("pending_commit")?,
        synced_commit: r.try_get("synced_commit")?,
        last_error: r.try_get("last_error")?,
        synced_at: r
            .try_get::<Option<String>, _>("synced_at")?
            .map(|s| ts::dec(&s))
            .transpose()?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
        sync_lease: r.try_get("sync_lease")?,
    })
}

fn source_from(x: &AgentSourceWrite, row: &sqlx::sqlite::SqliteRow) -> StoreResult<AgentSource> {
    Ok(AgentSource {
        id: Uuid::parse_str(&row.try_get::<String, _>("id")?)
            .map_err(|e| StoreError::Corrupt(e.to_string()))?,
        repo: x.repo.clone(),
        path: x.path.clone(),
        reference: x.reference.clone(),
        revision: x.revision.clone(),
        policy: x.policy.clone(),
        mode: x.mode.clone(),
        applies_to: serde_json::from_str(&row.try_get::<String, _>("applies_to")?)
            .map_err(|e| StoreError::Corrupt(e.to_string()))?,
        audience: x.audience.clone(),
        live_commit: x.live_commit.clone(),
        seen_commit: x.seen_commit.clone(),
        license: row.try_get("license")?,
        behind_by: row.try_get("behind_by")?,
        behind_of: row.try_get("behind_of")?,
        origin: row.try_get("origin")?,
        auto_install: row.try_get("auto_install")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        updated_at: x.now,
    })
}
