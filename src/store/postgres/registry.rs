use super::PostgresStore;
use crate::store::*;
use sqlx::Row;
use uuid::Uuid;

/// The advisory-lock class of a registry's reads (two-key form, apart from every other class).
const REGISTRY_LOCK_CLASS: i32 = 0x7265_6773; // "regs"

// A sink's failures, retry time and lease are the effects queue's: a claim counts one
// attempt ahead of the failures it carries, and a dead sink keeps the attempts it died with.
macro_rules! sink_queue_cols {
    () => {
        "COALESCE(CASE WHEN q.state='leased' THEN GREATEST(q.attempts-1,0) ELSE q.attempts END,0)::int4 AS failures,\
         CASE WHEN q.state IN ('pending','leased') AND q.attempts>CASE WHEN q.state='leased' THEN 1 ELSE 0 END THEN q.next_attempt_at END AS next_attempt_at,\
         q.lease_token,q.lease_until"
    };
}

impl PostgresStore {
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
            sqlx::query("INSERT INTO source_disables(scope_id,project_id,kind,target,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4) ON CONFLICT DO NOTHING")
                .bind(project).bind(kind).bind(target).bind(now)
                .execute(&mut *tx).await?;
        } else {
            sqlx::query("DELETE FROM source_disables WHERE scope_id=axl_current_scope() AND project_id=$1 AND kind=$2 AND target=$3")
                .bind(project).bind(kind).bind(target)
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn source_disables(&self, project: Uuid) -> StoreResult<Vec<SourceDisable>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id,kind,target,created_at FROM source_disables WHERE scope_id=axl_current_scope() AND project_id=$1 ORDER BY kind,target")
            .bind(project).fetch_all(&mut *conn).await?;
        rows.into_iter()
            .map(|r| {
                Ok(SourceDisable {
                    project_id: r.try_get("project_id")?,
                    kind: r.try_get("kind")?,
                    target: r.try_get("target")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }
    pub(super) async fn put_source(&self, x: &AgentSourceWrite) -> StoreResult<AgentSource> {
        let mut tx = self.db.write().await?;
        let row = sqlx::query("INSERT INTO sources(scope_id,id,repo,path,ref,rev,policy,mode,applies_to,audience,live_commit,seen_commit,created_at,updated_at,origin) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12,$13) ON CONFLICT(scope_id,repo) DO UPDATE SET path=excluded.path,ref=excluded.ref,rev=excluded.rev,policy=excluded.policy,mode=excluded.mode,applies_to=CASE WHEN sources.applies_to='\"all\"'::jsonb OR excluded.applies_to='\"all\"'::jsonb THEN '\"all\"'::jsonb ELSE COALESCE((SELECT jsonb_agg(v ORDER BY ord) FROM (SELECT value AS v,MIN(ord) AS ord FROM (SELECT value,ordinality AS ord FROM jsonb_array_elements(sources.applies_to) WITH ORDINALITY UNION ALL SELECT value,1000000+ordinality AS ord FROM jsonb_array_elements(excluded.applies_to) WITH ORDINALITY) entries GROUP BY value) merged),'[]'::jsonb) END,audience=excluded.audience,seen_commit=excluded.seen_commit,updated_at=excluded.updated_at RETURNING id,created_at,applies_to,license,behind_by,behind_of,origin,auto_install")
            .bind(x.id).bind(&x.repo).bind(&x.path).bind(&x.reference).bind(&x.revision).bind(&x.policy).bind(&x.mode)
            .bind(&x.applies_to).bind(&x.audience).bind(&x.live_commit).bind(&x.seen_commit).bind(x.now).bind(&x.origin).fetch_one(&mut *tx).await?;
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
        let row = sqlx::query("UPDATE sources SET path=$2,ref=$3,rev=$4,policy=$5,mode=$6,applies_to=CASE WHEN sources.applies_to='\"all\"'::jsonb OR $7::jsonb='\"all\"'::jsonb THEN '\"all\"'::jsonb ELSE COALESCE((SELECT jsonb_agg(v ORDER BY ord) FROM (SELECT value AS v,MIN(ord) AS ord FROM (SELECT value,ordinality AS ord FROM jsonb_array_elements(sources.applies_to) WITH ORDINALITY UNION ALL SELECT value,1000000+ordinality AS ord FROM jsonb_array_elements($7::jsonb) WITH ORDINALITY) entries GROUP BY value) merged),'[]'::jsonb) END,audience=$8,seen_commit=$9,updated_at=$10 WHERE scope_id=axl_current_scope() AND id=$1 AND rev=$11 AND policy=$12 RETURNING id,created_at,applies_to,license,behind_by,behind_of,origin,auto_install")
            .bind(x.id).bind(&x.path).bind(&x.reference).bind(&x.revision).bind(&x.policy).bind(&x.mode)
            .bind(&x.applies_to).bind(&x.audience).bind(&x.seen_commit).bind(x.now).bind(expect_rev).bind(expect_policy)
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
        let rows = sqlx::query("SELECT id,repo,path,ref,rev,policy,mode,applies_to,audience,live_commit,seen_commit,license,behind_by,behind_of,origin,auto_install,created_at,updated_at FROM sources WHERE scope_id=axl_current_scope() ORDER BY repo").fetch_all(&mut *conn).await?;
        rows.into_iter()
            .map(|r| {
                Ok(AgentSource {
                    id: r.try_get("id")?,
                    repo: r.try_get("repo")?,
                    path: r.try_get("path")?,
                    reference: r.try_get("ref")?,
                    revision: r.try_get("rev")?,
                    policy: r.try_get("policy")?,
                    mode: r.try_get("mode")?,
                    applies_to: r.try_get("applies_to")?,
                    audience: r.try_get("audience")?,
                    live_commit: r.try_get("live_commit")?,
                    seen_commit: r.try_get("seen_commit")?,
                    license: r.try_get("license")?,
                    behind_by: r.try_get("behind_by")?,
                    behind_of: r.try_get("behind_of")?,
                    origin: r.try_get("origin")?,
                    auto_install: r.try_get("auto_install")?,
                    created_at: r.try_get("created_at")?,
                    updated_at: r.try_get("updated_at")?,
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
        sqlx::query("UPDATE sources SET license=$2,behind_by=$3,behind_of=$4 WHERE scope_id=axl_current_scope() AND id=$1")
            .bind(id).bind(license).bind(behind.map(|b| b.0)).bind(behind.map(|b| b.1))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn set_source_auto_install(&self, id: Uuid, on: bool) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // Turning it off needs no check; on only for a workspace source.
        let done = sqlx::query("UPDATE sources SET auto_install=$2 WHERE scope_id=axl_current_scope() AND id=$1 AND (NOT $2 OR applies_to='\"all\"'::jsonb)")
            .bind(id).bind(on)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }
    pub(super) async fn set_source_applies_to(
        &self,
        id: Uuid,
        applies_to: &serde_json::Value,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query("UPDATE sources SET applies_to=$2,auto_install=auto_install AND $2::jsonb='\"all\"'::jsonb WHERE scope_id=axl_current_scope() AND id=$1")
            .bind(id).bind(applies_to)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }
    pub(super) async fn remove_source(&self, id: Uuid) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("DELETE FROM sources WHERE scope_id=axl_current_scope() AND id=$1")
            .bind(id)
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
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(x.id).bind(x.project_id).bind(x.source_id).bind(&x.commit_sha).bind(&x.path).bind(&x.blob_sha).bind(&x.parsed_json).bind(&x.errors).bind(&x.state).bind(x.created_at).execute(&mut *tx).await?;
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
        sqlx::query("INSERT INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4) ON CONFLICT(scope_id,sha) DO NOTHING").bind(&x.sha).bind(&x.content).bind(x.content.len() as i64).bind(x.created_at).execute(&mut *tx).await?;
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
        // The binding row stays locked until commit, so a re-bind waits for this write.
        if let Some(token) = fence {
            // A project's file is fenced by its sync row's lease, the workspace's by the binding's.
            let held: Option<i32> = match x.project_id {
                Some(p) => sqlx::query_scalar("SELECT 1 FROM effects_queue WHERE scope_id = axl_current_scope() AND kind = $1 AND effect_key = $2 AND lease_token::text = $3 AND state = 'leased' FOR UPDATE")
                    .bind(PROJECT_CONFIG_SYNC).bind(p.to_string()).bind(token).fetch_optional(&mut *tx).await?,
                None => {
                    // The binding first, then the queue row (the order a re-bind takes); the
                    // second statement reads the token after the binding lock is held.
                    let bound: Option<i32> = sqlx::query_scalar("SELECT 1 FROM config_bindings WHERE scope_id = axl_current_scope() FOR UPDATE")
                        .fetch_optional(&mut *tx).await?;
                    match bound {
                        Some(_) => sqlx::query_scalar("SELECT 1 FROM effects_queue WHERE scope_id = axl_current_scope() AND kind = 'config_sync' AND effect_key = 'binding' AND state = 'leased' AND lease_token = $1 FOR UPDATE")
                            .bind(crate::store::config_sync_lease_token(token)).fetch_optional(&mut *tx).await?,
                        None => None,
                    }
                }
            };
            if held.is_none() {
                return Err(StoreError::NotFound(LEASE_LOST));
            }
        }
        if x.state == "applied" {
            // One writer per scope at a time: the live row read here stays live.
            super::common::scope_lock(&mut tx, super::common::CONFIG_LOCK).await?;
            let live: Option<Uuid> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id = axl_current_scope() AND state = 'applied' AND project_id IS NOT DISTINCT FROM $1 AND path = $2 ORDER BY created_at DESC, id DESC LIMIT 1")
                .bind(x.project_id).bind(&x.path).fetch_optional(&mut *tx).await?;
            if live != replaces {
                return Ok(None);
            }
        }
        if let Some((id, actor)) = approve {
            let r = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=$1,decided_at=$2 WHERE scope_id=axl_current_scope() AND id=$3 AND state='open'")
                .bind(actor).bind(x.created_at).bind(id).execute(&mut *tx).await?;
            if r.rows_affected() != 1 {
                return Err(StoreError::NotFound("pending change"));
            }
        }
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(x.id).bind(x.project_id).bind(x.source_id).bind(&x.commit_sha).bind(&x.path).bind(&x.blob_sha).bind(&x.parsed_json).bind(&x.errors).bind(&x.state).bind(x.created_at).execute(&mut *tx).await?;
        if let Some(blob) = &x.blob_sha {
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING")
                .bind(x.id).bind(&x.path).bind(blob).execute(&mut *tx).await?;
        }
        if let Some(prefix) = supersede {
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=$1 WHERE scope_id=axl_current_scope() AND state='open' AND starts_with(subject, $2)")
                .bind(x.created_at).bind(prefix).execute(&mut *tx).await?;
        }
        for c in changes {
            sqlx::query("INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,'open',$7)")
                .bind(c.id).bind(&c.kind).bind(&c.subject).bind(&c.from_value).bind(&c.to_value).bind(c.snapshot_id).bind(c.created_at).execute(&mut *tx).await?;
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
    pub(super) async fn live_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        self.config_snapshots_where("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json AS parsed_json,errors AS errors,state,created_at FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = axl_current_scope() AND state = 'applied') s WHERE rn = 1 ORDER BY created_at")
            .await
    }
    pub(super) async fn refused_config_snapshots(&self) -> StoreResult<Vec<ConfigSnapshot>> {
        // The newest refused snapshot of each (project, path), unless a fetched file applied
        // after it (an approval's snapshot names its change as `source_id`, so it does not
        // count: the newer file is still refused).
        self.config_snapshots_where("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json AS parsed_json,errors AS errors,state,created_at FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = axl_current_scope() AND state = 'refused') r WHERE rn = 1 AND NOT EXISTS (SELECT 1 FROM config_snapshots a WHERE a.scope_id = axl_current_scope() AND a.state = 'applied' AND a.source_id IS NULL AND a.project_id IS NOT DISTINCT FROM r.project_id AND a.path = r.path AND (a.created_at > r.created_at OR (a.created_at = r.created_at AND a.id > r.id))) ORDER BY created_at")
            .await
    }
    /// The snapshots `sql` selects.
    async fn config_snapshots_where(&self, sql: &'static str) -> StoreResult<Vec<ConfigSnapshot>> {
        use sqlx::Row;
        let rows = sqlx::query(sql)
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(ConfigSnapshot {
                    id: r.try_get("id")?,
                    project_id: r.try_get("project_id")?,
                    source_id: r.try_get("source_id")?,
                    commit_sha: r.try_get("commit_sha")?,
                    path: r.try_get("path")?,
                    blob_sha: r.try_get("blob_sha")?,
                    parsed_json: r.try_get("parsed_json")?,
                    errors: r.try_get("errors")?,
                    state: r.try_get("state")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }
    pub(super) async fn open_pending_changes(&self) -> StoreResult<Vec<PendingChange>> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT id,kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at FROM pending_changes WHERE scope_id = axl_current_scope() AND state = 'open' ORDER BY created_at, id")
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(PendingChange {
                    id: r.try_get("id")?,
                    kind: r.try_get("kind")?,
                    subject: r.try_get("subject")?,
                    from_value: r.try_get("from_value")?,
                    to_value: r.try_get("to_value")?,
                    snapshot_id: r.try_get("snapshot_id")?,
                    state: r.try_get("state")?,
                    decided_by: r.try_get("decided_by")?,
                    decided_at: r.try_get("decided_at")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }
    pub(super) async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING").bind(x.snapshot_id).bind(&x.path).bind(&x.blob_sha).execute(&mut *tx).await?;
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
            // Serialized per prefix: a concurrent replacement's new card is committed (and seen
            // by the UPDATE's fresh snapshot) before this one runs, so only one stays open.
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/pending/' || $2 || '/' || $3))")
                .bind(REGISTRY_LOCK_CLASS).bind(&x.kind).bind(&r.prefix).execute(&mut *tx).await?;
            // The guard: a reader that saw an older source must not close the card of the
            // commit it serves now. The row stays locked until commit.
            let current = sqlx::query("UPDATE sources SET rev=rev WHERE scope_id=axl_current_scope() AND id=$1 AND rev=$2")
                .bind(r.source_id).bind(&r.expect_rev).execute(&mut *tx).await?;
            if current.rows_affected() == 0 {
                return Ok(None);
            }
            // starts_with, not LIKE: repository names contain `_`.
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=$1 WHERE scope_id=axl_current_scope() AND kind=$2 AND state='open' AND subject<>$3 AND starts_with(subject,$4)")
                .bind(x.created_at).bind(&x.kind).bind(&x.subject).bind(&r.prefix).execute(&mut *tx).await?;
        }
        // A replacement asks once: an open card for the same subject is kept, not doubled.
        let insert = if replace.is_some() {
            "INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) SELECT axl_current_scope(),$1,$2,$3,$4,$5,$6,'open',$7 WHERE NOT EXISTS (SELECT 1 FROM pending_changes WHERE scope_id=axl_current_scope() AND kind=$2 AND subject=$3 AND state='open')"
        } else {
            "INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,'open',$7)"
        };
        let inserted = sqlx::query(insert)
            .bind(x.id)
            .bind(&x.kind)
            .bind(&x.subject)
            .bind(&x.from_value)
            .bind(&x.to_value)
            .bind(x.snapshot_id)
            .bind(x.created_at)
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
        let Some(r) = sqlx::query("SELECT id,kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at FROM pending_changes WHERE scope_id=axl_current_scope() AND kind=$1 AND subject=$2 ORDER BY created_at DESC LIMIT 1")
            .bind(kind).bind(subject).fetch_optional(&mut *conn).await? else { return Ok(None); };
        Ok(Some(PendingChange {
            id: r.try_get("id")?,
            kind: r.try_get("kind")?,
            subject: r.try_get("subject")?,
            from_value: r.try_get("from_value")?,
            to_value: r.try_get("to_value")?,
            snapshot_id: r.try_get("snapshot_id")?,
            state: r.try_get("state")?,
            decided_by: r.try_get("decided_by")?,
            decided_at: r.try_get("decided_at")?,
            created_at: r.try_get("created_at")?,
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
        let r=sqlx::query("UPDATE pending_changes SET state=$1,decided_by=$2,decided_at=$3 WHERE scope_id=axl_current_scope() AND id=$4 AND state='open' AND $1 IN ('approved','rejected','superseded') RETURNING kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at").bind(state).bind(actor).bind(now).bind(id).fetch_optional(&mut *tx).await?.ok_or(StoreError::NotFound("pending change"))?;
        tx.commit().await?;
        use sqlx::Row;
        Ok(PendingChange {
            id,
            kind: r.try_get("kind")?,
            subject: r.try_get("subject")?,
            from_value: r.try_get("from_value")?,
            to_value: r.try_get("to_value")?,
            snapshot_id: r.try_get("snapshot_id")?,
            state: r.try_get("state")?,
            decided_by: r.try_get("decided_by")?,
            decided_at: r.try_get("decided_at")?,
            created_at: r.try_get("created_at")?,
        })
    }

    pub(super) async fn approve_extension_config_change(
        &self,
        review: &ExtensionConfigReviewWrite,
        replaces: Uuid,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        super::common::scope_lock(&mut tx, super::common::CONFIG_LOCK).await?;
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT kind FROM pending_changes WHERE scope_id=axl_current_scope() AND id=$1 AND state='open'",
        )
        .bind(review.pending_id)
        .fetch_optional(&mut *tx)
        .await?;
        if pending.as_deref() != Some("extension_enable") {
            return Err(StoreError::NotFound("pending extension config change"));
        }
        let snapshot = &review.snapshot;
        let live: Option<Uuid> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id=axl_current_scope() AND state='applied' AND project_id IS NOT DISTINCT FROM $1 AND path=$2 ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(snapshot.project_id).bind(&snapshot.path).fetch_optional(&mut *tx).await?;
        if live != Some(replaces) {
            return Err(StoreError::NotFound("active config snapshot"));
        }
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,'applied',$9)")
            .bind(snapshot.id).bind(snapshot.project_id).bind(snapshot.source_id).bind(&snapshot.commit_sha).bind(&snapshot.path).bind(&snapshot.blob_sha).bind(&snapshot.parsed_json).bind(&snapshot.errors).bind(snapshot.created_at).execute(&mut *tx).await?;
        if let Some(blob) = &snapshot.blob_sha {
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING")
                .bind(snapshot.id).bind(&snapshot.path).bind(blob).execute(&mut *tx).await?;
        }
        for approval in &review.approvals {
            sqlx::query("INSERT INTO extension_approvals(scope_id,project_id,registry_id,name,version,checksum,permissions,mode,state,created_at,updated_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$9) ON CONFLICT(scope_id,project_id,registry_id,name,version) DO UPDATE SET checksum=excluded.checksum,permissions=excluded.permissions,mode=excluded.mode,state=excluded.state,updated_at=excluded.updated_at,tools_hash=CASE WHEN $10 THEN NULL ELSE extension_approvals.tools_hash END")
                .bind(approval.project_id).bind(approval.registry_id).bind(&approval.name).bind(&approval.version).bind(&approval.checksum).bind(&approval.permissions).bind(&approval.mode).bind(&approval.state).bind(review.now).bind(approval.clears_pin).execute(&mut *tx).await?;
        }
        for audit in &review.audits {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(audit.id).bind(audit.project_id).bind(audit.registry_id).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(audit.created_at).execute(&mut *tx).await?;
        }
        let decided = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=$1,decided_at=$2 WHERE scope_id=axl_current_scope() AND id=$3 AND state='open'")
            .bind(&review.actor).bind(review.now).bind(review.pending_id).execute(&mut *tx).await?.rows_affected();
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
        super::common::scope_lock(&mut tx, super::common::CONFIG_LOCK).await?;
        let pending: Option<String> = sqlx::query_scalar("SELECT kind FROM pending_changes WHERE scope_id=axl_current_scope() AND id=$1 AND state='open'")
            .bind(review.pending_id).fetch_optional(&mut *tx).await?;
        if pending.as_deref() != Some("registry_subscription") {
            return Err(StoreError::NotFound("pending registry config change"));
        }
        let s = &review.snapshot;
        let live: Option<Uuid> = sqlx::query_scalar("SELECT id FROM config_snapshots WHERE scope_id=axl_current_scope() AND state='applied' AND project_id IS NOT DISTINCT FROM $1 AND path=$2 ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(s.project_id).bind(&s.path).fetch_optional(&mut *tx).await?;
        if live != Some(review.replaces) {
            return Err(StoreError::NotFound("active config snapshot"));
        }
        if !review.live_layers.is_empty() {
            let mut live: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY project_id, path ORDER BY created_at DESC, id DESC) AS rn FROM config_snapshots WHERE scope_id = axl_current_scope() AND state = 'applied') s WHERE rn = 1")
                .fetch_all(&mut *tx).await?;
            let mut read = review.live_layers.clone();
            live.sort();
            read.sort();
            if live != read {
                return Err(StoreError::NotFound("unchanged set of live config layers"));
            }
        }
        for read in &review.reads {
            let x = &read.registry;
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/' || $2 || '/' || $3 || '/' || $4))")
                .bind(REGISTRY_LOCK_CLASS).bind(&x.forge).bind(&x.host).bind(&x.repo).execute(&mut *tx).await?;
            let existing: Option<Uuid> = sqlx::query_scalar("SELECT id FROM extension_registries WHERE scope_id=axl_current_scope() AND forge=$1 AND host=$2 AND repo=$3")
                .bind(&x.forge).bind(&x.host).bind(&x.repo).fetch_optional(&mut *tx).await?;
            let id = existing.unwrap_or(x.id);
            let mut changed = Vec::new();
            for row in sqlx::query("SELECT parsed_json FROM config_snapshots WHERE scope_id=axl_current_scope() AND source_id=$1 AND state='valid' ORDER BY created_at DESC,id DESC LIMIT $2")
                .bind(id).bind(i64::from(read.history)).fetch_all(&mut *tx).await? {
                if let Some(old) = row.try_get::<Option<serde_json::Value>, _>("parsed_json")? { checksums_changed(&old, &read.parsed_json, &mut changed); }
            }
            if !changed.is_empty() {
                return Err(StoreError::Conflict("registry checksum changed".into()));
            }
            sqlx::query("INSERT INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4) ON CONFLICT(scope_id,sha) DO NOTHING")
                .bind(&read.blob.sha).bind(&read.blob.content).bind(read.blob.content.len() as i64).bind(x.now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,NULL,$2,$3,$4,$5,$6,'[]','valid',$7)")
                .bind(read.snapshot_id).bind(id).bind(&x.commit_sha).bind(&read.path).bind(&read.blob.sha).bind(&read.parsed_json).bind(x.now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3)")
                .bind(read.snapshot_id).bind(&read.path).bind(&read.blob.sha).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,'active',$6,$6,$7) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state='active',updated_at=excluded.updated_at,rev=excluded.rev")
                .bind(id).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(x.now).bind(&x.rev).execute(&mut *tx).await?;
        }
        for id in &review.removals {
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/' || forge || '/' || host || '/' || repo)) FROM extension_registries WHERE scope_id=axl_current_scope() AND id=$2")
                .bind(REGISTRY_LOCK_CLASS).bind(id).fetch_optional(&mut *tx).await?;
            sqlx::query("UPDATE extension_registries SET state='removed',updated_at=$2 WHERE scope_id=axl_current_scope() AND id=$1 AND state <> 'removed'")
                .bind(id).bind(review.now).execute(&mut *tx).await?;
        }
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,'applied',$9)")
            .bind(s.id).bind(s.project_id).bind(s.source_id).bind(&s.commit_sha).bind(&s.path).bind(&s.blob_sha).bind(&s.parsed_json).bind(&s.errors).bind(s.created_at).execute(&mut *tx).await?;
        if let Some(blob) = &s.blob_sha {
            sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING").bind(s.id).bind(&s.path).bind(blob).execute(&mut *tx).await?;
        }
        for audit in &review.audits {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8)").bind(audit.id).bind(audit.project_id).bind(audit.registry_id).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(audit.created_at).execute(&mut *tx).await?;
        }
        let done = sqlx::query("UPDATE pending_changes SET state='approved',decided_by=$1,decided_at=$2 WHERE scope_id=axl_current_scope() AND id=$3 AND state='open'").bind(&review.actor).bind(review.now).bind(review.pending_id).execute(&mut *tx).await?.rows_affected();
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
        let r=sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$7,$8) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state=excluded.state,updated_at=excluded.updated_at,rev=excluded.rev RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at").bind(x.id).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&x.state).bind(x.now).bind(&x.rev).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        use sqlx::Row;
        Ok(ExtensionRegistry {
            id: r.try_get("id")?,
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo: r.try_get("repo")?,
            commit_sha: r.try_get("commit_sha")?,
            rev: r.try_get("rev")?,
            state: r.try_get("state")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
        })
    }
    pub(super) async fn list_extension_registries(&self) -> StoreResult<Vec<ExtensionRegistry>> {
        use sqlx::Row;
        sqlx::query("SELECT id,forge,host,repo,commit_sha,rev,state,created_at,updated_at FROM extension_registries WHERE scope_id = axl_current_scope() ORDER BY created_at, id")
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|r| {
                Ok(ExtensionRegistry {
                    id: r.try_get("id")?,
                    forge: r.try_get("forge")?,
                    host: r.try_get("host")?,
                    repo: r.try_get("repo")?,
                    commit_sha: r.try_get("commit_sha")?,
                    rev: r.try_get("rev")?,
                    state: r.try_get("state")?,
                    created_at: r.try_get("created_at")?,
                    updated_at: r.try_get("updated_at")?,
                })
            })
            .collect()
    }
    pub(super) async fn latest_config_snapshot(
        &self,
        source_id: Uuid,
        commit_sha: &str,
    ) -> StoreResult<Option<ConfigSnapshot>> {
        sqlx::query("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at FROM config_snapshots WHERE scope_id = axl_current_scope() AND source_id = $1 AND commit_sha = $2 AND state = 'valid' ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(source_id)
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
        sqlx::query("SELECT id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at FROM config_snapshots WHERE scope_id = axl_current_scope() AND source_id = $1 AND state = 'valid' AND parsed_json->'entries' @> jsonb_build_array(jsonb_build_object('name', $2::text, 'version', $3::text, 'checksum', $4::text)) ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(source_id)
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
        let mut tx = self.db.write().await?;
        // One read per registry at a time, first adds included (no row to lock yet). Takes
        // no other advisory lock.
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/' || $2 || '/' || $3 || '/' || $4))")
            .bind(REGISTRY_LOCK_CLASS).bind(&x.forge).bind(&x.host).bind(&x.repo)
            .execute(&mut *tx).await?;
        let existing = sqlx::query("SELECT id,state FROM extension_registries WHERE scope_id = axl_current_scope() AND forge=$1 AND host=$2 AND repo=$3")
            .bind(&x.forge).bind(&x.host).bind(&x.repo)
            .fetch_optional(&mut *tx).await?
            .map(|r| Ok::<_, StoreError>((r.try_get::<Uuid, _>("id")?, r.try_get::<String, _>("state")?)))
            .transpose()?;
        if w.refresh && existing.as_ref().is_none_or(|(_, s)| s == "removed") {
            return Ok(RegistryReadOutcome::NotFound);
        }
        let id = existing.as_ref().map(|(id, _)| *id).unwrap_or(x.id);
        let mut changed = Vec::new();
        for r in sqlx::query("SELECT parsed_json FROM config_snapshots WHERE scope_id = axl_current_scope() AND source_id = $1 AND state = 'valid' ORDER BY created_at DESC, id DESC LIMIT $2")
            .bind(id).bind(i64::from(w.history))
            .fetch_all(&mut *tx).await?
        {
            if let Some(earlier) = r.try_get::<Option<serde_json::Value>, _>("parsed_json")? {
                checksums_changed(&earlier, &w.parsed_json, &mut changed);
            }
        }
        if !changed.is_empty() {
            return Ok(RegistryReadOutcome::ChecksumChanged(changed));
        }
        sqlx::query("INSERT INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4) ON CONFLICT(scope_id,sha) DO NOTHING")
            .bind(&w.blob.sha).bind(&w.blob.content).bind(w.blob.content.len() as i64).bind(x.now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(axl_current_scope(),$1,NULL,$2,$3,$4,$5,$6,'[]','valid',$7)")
            .bind(w.snapshot_id).bind(id).bind(&x.commit_sha).bind(&w.path).bind(&w.blob.sha).bind(&w.parsed_json).bind(x.now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(axl_current_scope(),$1,$2,$3)")
            .bind(w.snapshot_id).bind(&w.path).bind(&w.blob.sha)
            .execute(&mut *tx).await?;
        let r = if w.refresh {
            // Guarded too: a remove that committed after the lookup above wins, and the
            // dropped transaction takes the snapshot with it.
            match sqlx::query("UPDATE extension_registries SET commit_sha=$2,updated_at=$3 WHERE scope_id = axl_current_scope() AND id=$1 AND state <> 'removed' AND rev IS NOT DISTINCT FROM $4 RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at")
                .bind(id).bind(&x.commit_sha).bind(x.now).bind(&x.rev)
                .fetch_optional(&mut *tx).await?
            {
                Some(r) => r,
                None if existing.as_ref().is_some_and(|(_, s)| s != "removed") => {
                    return Ok(RegistryReadOutcome::Superseded);
                }
                None => return Ok(RegistryReadOutcome::NotFound),
            }
        } else {
            sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at,rev) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$7,$8) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state=excluded.state,updated_at=excluded.updated_at,rev=excluded.rev RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at")
                .bind(id).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&x.state).bind(x.now).bind(&x.rev)
                .fetch_one(&mut *tx).await?
        };
        tx.commit().await?;
        Ok(RegistryReadOutcome::Published(ExtensionRegistry {
            id: r.try_get("id")?,
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo: r.try_get("repo")?,
            commit_sha: r.try_get("commit_sha")?,
            rev: r.try_get("rev")?,
            state: r.try_get("state")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
        }))
    }
    pub(super) async fn put_config_binding(
        &self,
        x: &ConfigBindingWrite,
    ) -> StoreResult<ConfigBinding> {
        let mut tx = self.db.write().await?;
        // Another repo or branch starts afresh; the same one keeps its sync state.
        let row = sqlx::query("INSERT INTO config_bindings(scope_id,repo_id,repo,branch,trust_merges,created_at,updated_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$5) ON CONFLICT(scope_id) DO UPDATE SET pending_commit=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.pending_commit END,synced_commit=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.synced_commit END,last_error=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.last_error END,synced_at=CASE WHEN config_bindings.repo_id <> excluded.repo_id OR config_bindings.branch <> excluded.branch THEN NULL ELSE config_bindings.synced_at END,repo_id=excluded.repo_id,repo=excluded.repo,branch=excluded.branch,trust_merges=excluded.trust_merges,updated_at=excluded.updated_at RETURNING repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,NULL::text AS sync_lease")
            .bind(x.repo_id).bind(&x.repo).bind(&x.branch).bind(x.trust_merges).bind(x.now)
            .fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(axl_current_scope(),gen_random_uuid(),'config_sync','binding','config_binding',10,$1,$1,$1) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET state='pending',attempts=0,next_attempt_at=excluded.next_attempt_at,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=excluded.updated_at")
            .bind(x.now).execute(&mut *tx).await?;
        tx.commit().await?;
        binding_of(&row)
    }
    pub(super) async fn get_config_binding(&self) -> StoreResult<Option<ConfigBinding>> {
        sqlx::query("SELECT repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,NULL::text AS sync_lease FROM config_bindings WHERE scope_id = axl_current_scope()")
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
        let n = sqlx::query("UPDATE config_bindings SET pending_commit=$3,updated_at=$4 WHERE scope_id = axl_current_scope() AND lower(repo) = lower($1) AND branch = $2")
            .bind(repo).bind(branch).bind(commit).bind(now)
            .execute(&mut *tx).await?.rows_affected();
        if n > 0 {
            sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(axl_current_scope(),gen_random_uuid(),'config_sync','binding','config_binding',10,$1,$1,$1) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET state=CASE WHEN effects_queue.state='leased' THEN 'leased' ELSE 'pending' END,attempts=CASE WHEN effects_queue.state='leased' THEN effects_queue.attempts ELSE 0 END,next_attempt_at=CASE WHEN effects_queue.state='leased' THEN effects_queue.next_attempt_at ELSE excluded.next_attempt_at END,updated_at=excluded.updated_at")
                .bind(now).execute(&mut *tx).await?;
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
        sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=$1,updated_at=$1 WHERE scope_id=axl_current_scope() AND kind='config_sync' AND effect_key='binding' AND state='done' AND EXISTS (SELECT 1 FROM config_bindings b WHERE b.scope_id=axl_current_scope())")
            .bind(now).execute(&mut *tx).await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$1 WHERE scope_id=axl_current_scope() AND kind='config_sync' AND state='leased' AND lease_until<=$1 AND attempts>=max_attempts")
            .bind(now).execute(&mut *tx).await?;
        // The queue row is the lease: its token is derived from the caller's.
        let claimed = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=$1,lease_until=$2,updated_at=$3 WHERE scope_id=axl_current_scope() AND kind='config_sync' AND effect_key='binding' AND state IN ('pending','leased') AND next_attempt_at<=$3 AND (lease_until IS NULL OR lease_until<=$3) AND attempts<max_attempts AND EXISTS (SELECT 1 FROM config_bindings b WHERE b.scope_id=axl_current_scope())")
            .bind(crate::store::config_sync_lease_token(token)).bind(until).bind(now).execute(&mut *tx).await?.rows_affected();
        let row = if claimed > 0 {
            sqlx::query("SELECT repo_id,repo,branch,trust_merges,pending_commit,synced_commit,last_error,synced_at,created_at,updated_at,$1::text AS sync_lease FROM config_bindings WHERE scope_id=axl_current_scope()")
                .bind(token).fetch_optional(&mut *tx).await?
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
        // The binding row first, then its queue row: the order `queue_config_sync` and a
        // re-bind take.
        sqlx::query("SELECT 1 FROM config_bindings WHERE scope_id=axl_current_scope() FOR UPDATE")
            .fetch_optional(&mut *tx)
            .await?;
        let queue = sqlx::query("SELECT id,attempts,max_attempts FROM effects_queue WHERE scope_id=axl_current_scope() AND kind='config_sync' AND effect_key='binding' AND state='leased' AND lease_token=$1 FOR UPDATE")
            .bind(crate::store::config_sync_lease_token(token)).fetch_optional(&mut *tx).await?;
        let Some(queue) = queue else {
            tx.rollback().await?;
            return Ok(false);
        };
        let n = sqlx::query("UPDATE config_bindings SET pending_commit=CASE WHEN pending_commit IS NOT DISTINCT FROM $1 THEN NULL ELSE pending_commit END,synced_commit=COALESCE($2,synced_commit),last_error=$3,synced_at=CASE WHEN $2::text IS NULL THEN synced_at ELSE $4 END WHERE scope_id = axl_current_scope()")
            .bind(seen).bind(synced).bind(error).bind(now)
            .execute(&mut *tx).await?.rows_affected();
        if n == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let id: Uuid = queue.try_get("id")?;
        let attempts: i64 = queue.try_get("attempts")?;
        let max_attempts: i64 = queue.try_get("max_attempts")?;
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT pending_commit FROM config_bindings WHERE scope_id=axl_current_scope()",
        )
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
        sqlx::query("UPDATE effects_queue SET state=$2,lease_token=NULL,lease_until=NULL,next_attempt_at=$3,attempts=CASE WHEN $4 THEN 0 ELSE attempts END,last_error_class=$5,updated_at=$6 WHERE scope_id=axl_current_scope() AND id=$1 AND state='leased'")
            .bind(id).bind(state)
            .bind(next).bind(newer_push).bind(error.map(|_| "config_sync")).bind(now)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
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
        // The lock `publish_registry_read` takes, so a disable or remove never lands in the
        // middle of a read being published.
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/' || forge || '/' || host || '/' || repo)) FROM extension_registries WHERE scope_id = axl_current_scope() AND id = $2")
            .bind(REGISTRY_LOCK_CLASS).bind(id)
            .fetch_optional(&mut *tx).await?;
        let r = sqlx::query("UPDATE extension_registries SET commit_sha=COALESCE($2,commit_sha),state=COALESCE($3,state),updated_at=$4 WHERE scope_id = axl_current_scope() AND id=$1 AND state <> 'removed' RETURNING id,forge,host,repo,commit_sha,rev,state,created_at,updated_at")
            .bind(id).bind(commit_sha).bind(state).bind(now)
            .fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let Some(r) = r else { return Ok(None) };
        Ok(Some(ExtensionRegistry {
            id: r.try_get("id")?,
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo: r.try_get("repo")?,
            commit_sha: r.try_get("commit_sha")?,
            rev: r.try_get("rev")?,
            state: r.try_get("state")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
        }))
    }
    pub(super) async fn put_extension_approval(
        &self,
        x: &ExtensionApprovalWrite,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO extension_approvals(scope_id,project_id,registry_id,name,version,checksum,permissions,mode,state,created_at,updated_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$9) ON CONFLICT(scope_id,project_id,registry_id,name,version) DO UPDATE SET checksum=excluded.checksum,permissions=excluded.permissions,mode=excluded.mode,state=excluded.state,updated_at=excluded.updated_at,tools_hash=CASE WHEN $10 THEN NULL ELSE extension_approvals.tools_hash END").bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(&x.version).bind(&x.checksum).bind(&x.permissions).bind(&x.mode).bind(&x.state).bind(x.now).bind(x.clears_pin).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn extension_approvals(
        &self,
        project_id: Uuid,
    ) -> StoreResult<Vec<ExtensionApproval>> {
        sqlx::query("SELECT project_id,registry_id,name,version,checksum,permissions,mode,state,updated_at,tools_hash FROM extension_approvals WHERE scope_id=axl_current_scope() AND project_id=$1 ORDER BY registry_id,name,version")
            .bind(project_id).fetch_all(&mut *self.db.read().await?).await?.iter().map(approval_of).collect()
    }
    pub(super) async fn all_extension_approvals(&self) -> StoreResult<Vec<ExtensionApproval>> {
        sqlx::query("SELECT project_id,registry_id,name,version,checksum,permissions,mode,state,updated_at,tools_hash FROM extension_approvals WHERE scope_id=axl_current_scope() ORDER BY project_id,registry_id,name,version")
            .fetch_all(&mut *self.db.read().await?).await?.iter().map(approval_of).collect()
    }
    pub(super) async fn event_sinks(&self) -> StoreResult<Vec<EventSink>> {
        sqlx::query(concat!("SELECT e.project_id,e.registry_id,e.name,e.cursor_seq,", sink_queue_cols!(), ",e.last_error,e.last_delivered_at,NULL::text AS lease_holder,e.start_after,e.created_at,e.updated_at FROM event_sinks e LEFT JOIN effects_queue q ON q.scope_id=e.scope_id AND q.kind='event_sink' AND q.effect_key=e.project_id::text || ':' || e.registry_id::text || ':' || e.name WHERE e.scope_id=axl_current_scope() ORDER BY e.project_id,e.registry_id,e.name"))
            .fetch_all(&mut *self.db.read().await?).await?.iter().map(sink_of).collect()
    }
    pub(super) async fn claim_event_sink(
        &self,
        x: &EventSinkClaim,
    ) -> StoreResult<Option<EventSink>> {
        let mut tx = self.db.write().await?;
        let effect_key = format!("{}:{}:{}", x.project_id, x.registry_id, x.name);
        sqlx::query("INSERT INTO event_sinks(scope_id,project_id,registry_id,name,cursor_seq,start_after,created_at,updated_at) VALUES(axl_current_scope(),$1,$2,$3,COALESCE((SELECT MIN(seq) FROM outbox WHERE scope_id = axl_current_scope() AND created_at >= $4) - 1,(SELECT COALESCE(MAX(seq),0) FROM outbox WHERE scope_id = axl_current_scope())),$4,$5,$5) ON CONFLICT(scope_id,project_id,registry_id,name) DO NOTHING")
            .bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(x.start_after).bind(x.now)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,created_at,updated_at) SELECT scope_id,$4,'event_sink',$5,'event_sink:' || $5,'pending',0,10,$6,created_at,$6 FROM event_sinks WHERE scope_id=axl_current_scope() AND project_id=$1 AND registry_id=$2 AND name=$3 ON CONFLICT(scope_id,kind,effect_key) DO NOTHING")
            .bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(Uuid::now_v7()).bind(&effect_key).bind(x.now).execute(&mut *tx).await?;
        // Keep the last claim time in updated_at as the approval freshness boundary. An
        // explicit approval written while the lease was active must still reopen this row.
        sqlx::query("UPDATE effects_queue SET state='dead',attempts=max_attempts,lease_token=NULL,lease_until=NULL,last_error_class=COALESCE(last_error_class,'lease_expired') WHERE scope_id=axl_current_scope() AND kind='event_sink' AND effect_key=$1 AND state='leased' AND lease_until<=$2 AND attempts>=max_attempts")
            .bind(&effect_key).bind(x.now).execute(&mut *tx).await?;
        // A dead sink reopens only after its approval is explicitly updated. Merely polling
        // an enabled sink must not bypass the queue's attempt cap after a worker crash.
        let reopened = sqlx::query("UPDATE effects_queue q SET state='pending',attempts=0,next_attempt_at=$2,last_error_class=NULL,updated_at=$2 WHERE q.scope_id=axl_current_scope() AND q.kind='event_sink' AND q.effect_key=$1 AND q.state='dead' AND EXISTS (SELECT 1 FROM event_sinks e JOIN extension_approvals a ON a.scope_id=e.scope_id AND a.project_id=e.project_id AND a.registry_id=e.registry_id AND a.name=e.name WHERE e.scope_id=q.scope_id AND e.project_id=$3 AND e.registry_id=$4 AND e.name=$5 AND a.state='enabled' AND a.updated_at>q.updated_at)")
            .bind(&effect_key).bind(x.now).bind(x.project_id).bind(x.registry_id).bind(&x.name).execute(&mut *tx).await?.rows_affected();
        if reopened > 0 {
            sqlx::query("UPDATE event_sinks SET last_error=NULL,updated_at=$4 WHERE scope_id=axl_current_scope() AND project_id=$1 AND registry_id=$2 AND name=$3")
                .bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(x.now).execute(&mut *tx).await?;
        }
        let token = Uuid::now_v7();
        let claimed = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=$2,lease_until=$3,updated_at=$4 WHERE scope_id=axl_current_scope() AND kind='event_sink' AND effect_key=$1 AND state IN ('pending','leased') AND (lease_until IS NULL OR lease_until<=$4) AND next_attempt_at<=$4 AND attempts<max_attempts")
            .bind(&effect_key).bind(token).bind(x.until).bind(x.now).execute(&mut *tx).await?.rows_affected();
        if claimed == 0 {
            tx.commit().await?;
            return Ok(None);
        }
        let row = sqlx::query(concat!("SELECT e.project_id,e.registry_id,e.name,e.cursor_seq,", sink_queue_cols!(), ",e.last_error,e.last_delivered_at,$5::text AS lease_holder,e.start_after,e.created_at,e.updated_at FROM event_sinks e JOIN effects_queue q ON q.scope_id=e.scope_id AND q.kind='event_sink' AND q.effect_key=$4 WHERE e.scope_id=axl_current_scope() AND e.project_id=$1 AND e.registry_id=$2 AND e.name=$3"))
            .bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(&effect_key).bind(&x.holder).fetch_optional(&mut *tx).await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Err(StoreError::Corrupt(
                "claimed event sink has no cursor row".into(),
            ));
        };
        tx.commit().await?;
        sink_of(&row).map(Some)
    }
    pub(super) async fn settle_event_sink(&self, x: &EventSinkSettle) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let effect_key = format!("{}:{}:{}", x.project_id, x.registry_id, x.name);
        let q = if x.stop.is_some() {
            sqlx::query("UPDATE effects_queue SET state='dead',attempts=max_attempts,lease_token=NULL,lease_until=NULL,last_error_class=COALESCE($3,last_error_class),updated_at=$4 WHERE scope_id=axl_current_scope() AND kind='event_sink' AND effect_key=$1 AND state='leased' AND lease_token=$2 AND lease_until>$4")
                .bind(&effect_key).bind(x.lease_token).bind(&x.last_error).bind(x.now).execute(&mut *tx).await?.rows_affected()
        } else {
            sqlx::query("UPDATE effects_queue SET state='pending',attempts=$3,next_attempt_at=COALESCE($4,next_attempt_at),lease_token=NULL,lease_until=NULL,last_error_class=$5,updated_at=$6 WHERE scope_id=axl_current_scope() AND kind='event_sink' AND effect_key=$1 AND state='leased' AND lease_token=$2 AND lease_until>$6")
                .bind(&effect_key).bind(x.lease_token).bind(x.failures).bind(x.next_attempt_at.or(Some(x.now))).bind(&x.last_error).bind(x.now).execute(&mut *tx).await?.rows_affected()
        };
        if q == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        // The queue row above fenced the lease; the sink row keeps the cursor.
        let n = sqlx::query("UPDATE event_sinks SET cursor_seq=$4,last_error=$5,last_delivered_at=COALESCE($6,last_delivered_at),updated_at=$7 WHERE scope_id=axl_current_scope() AND project_id=$1 AND registry_id=$2 AND name=$3")
            .bind(x.project_id).bind(x.registry_id).bind(&x.name)
            .bind(x.cursor_seq).bind(&x.last_error).bind(x.delivered_at).bind(x.now)
            .execute(&mut *tx).await?.rows_affected();
        if n == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some((version, checksum)) = &x.stop {
            sqlx::query("UPDATE extension_approvals SET state='stopped',updated_at=$6 WHERE scope_id=axl_current_scope() AND project_id=$1 AND registry_id=$2 AND name=$3 AND version=$4 AND checksum=$5 AND state='enabled'")
                .bind(x.project_id).bind(x.registry_id).bind(&x.name).bind(version).bind(checksum).bind(x.now)
                .execute(&mut *tx).await?;
        }
        if let Some(a) = &x.audit {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8)").bind(a.id).bind(a.project_id).bind(a.registry_id).bind(&a.extension_name).bind(&a.action).bind(&a.outcome).bind(&a.actor).bind(a.created_at).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
    pub(super) async fn set_registry_secret(
        &self,
        id: Uuid,
        sealed: &[u8],
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE extension_registries SET signing_secret=$2, updated_at=$3 WHERE scope_id = axl_current_scope() AND id=$1 AND state <> 'removed'")
            .bind(id).bind(sealed).bind(now)
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n > 0)
    }
    pub(super) async fn registry_secret(&self, id: Uuid) -> StoreResult<Option<Vec<u8>>> {
        let v: Option<Option<Vec<u8>>> = sqlx::query_scalar("SELECT signing_secret FROM extension_registries WHERE scope_id = axl_current_scope() AND id=$1")
            .bind(id)
            .fetch_optional(&mut *self.db.read().await?).await?;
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
        let state: Option<String> = sqlx::query_scalar("UPDATE extension_approvals SET tools_hash=COALESCE(tools_hash,$6), state=CASE WHEN tools_hash IS NULL OR tools_hash=$6 THEN state ELSE 'stopped' END, updated_at=$7 WHERE scope_id=axl_current_scope() AND project_id=$1 AND registry_id=$2 AND name=$3 AND version=$4 AND checksum=$5 AND state='enabled' RETURNING state")
            .bind(key.project_id).bind(key.registry_id).bind(&key.name).bind(&key.version).bind(&key.checksum).bind(tools_hash).bind(now).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(state)
    }
    pub(super) async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8)").bind(x.id).bind(x.project_id).bind(x.registry_id).bind(&x.extension_name).bind(&x.action).bind(&x.outcome).bind(&x.actor).bind(x.created_at).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn extension_audit(&self, limit: u32) -> StoreResult<Vec<ExtensionAudit>> {
        use sqlx::Row;
        sqlx::query("SELECT id,project_id,registry_id,extension_name,action,outcome,actor,created_at FROM extension_audit WHERE scope_id=axl_current_scope() ORDER BY created_at DESC,id DESC LIMIT $1")
            .bind(i64::from(limit.min(500))).fetch_all(&mut *self.db.read().await?).await?.iter().map(|r| {
                Ok(ExtensionAudit { id:r.try_get("id")?, project_id:r.try_get("project_id")?, registry_id:r.try_get("registry_id")?, extension_name:r.try_get("extension_name")?, action:r.try_get("action")?, outcome:r.try_get("outcome")?, actor:r.try_get("actor")?, created_at:r.try_get("created_at")? })
            }).collect()
    }
}

fn approval_of(r: &sqlx::postgres::PgRow) -> StoreResult<ExtensionApproval> {
    use sqlx::Row;
    Ok(ExtensionApproval {
        project_id: r.try_get("project_id")?,
        registry_id: r.try_get("registry_id")?,
        name: r.try_get("name")?,
        version: r.try_get("version")?,
        checksum: r.try_get("checksum")?,
        permissions: r.try_get("permissions")?,
        mode: r.try_get("mode")?,
        state: r.try_get("state")?,
        updated_at: r.try_get("updated_at")?,
        tools_hash: r.try_get("tools_hash")?,
    })
}

fn sink_of(r: &sqlx::postgres::PgRow) -> StoreResult<EventSink> {
    use sqlx::Row;
    Ok(EventSink {
        project_id: r.try_get("project_id")?,
        registry_id: r.try_get("registry_id")?,
        name: r.try_get("name")?,
        cursor_seq: r.try_get("cursor_seq")?,
        failures: r.try_get("failures")?,
        next_attempt_at: r.try_get("next_attempt_at")?,
        last_error: r.try_get("last_error")?,
        last_delivered_at: r.try_get("last_delivered_at")?,
        lease_holder: r.try_get("lease_holder")?,
        lease_token: r.try_get("lease_token")?,
        lease_until: r.try_get("lease_until")?,
        start_after: r.try_get("start_after")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn snapshot_of(r: &sqlx::postgres::PgRow) -> StoreResult<ConfigSnapshot> {
    use sqlx::Row;
    Ok(ConfigSnapshot {
        id: r.try_get("id")?,
        project_id: r.try_get("project_id")?,
        source_id: r.try_get("source_id")?,
        commit_sha: r.try_get("commit_sha")?,
        path: r.try_get("path")?,
        blob_sha: r.try_get("blob_sha")?,
        parsed_json: r.try_get("parsed_json")?,
        errors: r.try_get("errors")?,
        state: r.try_get("state")?,
        created_at: r.try_get("created_at")?,
    })
}

fn binding_of(r: &sqlx::postgres::PgRow) -> StoreResult<ConfigBinding> {
    use sqlx::Row;
    Ok(ConfigBinding {
        repo_id: r.try_get("repo_id")?,
        repo: r.try_get("repo")?,
        branch: r.try_get("branch")?,
        trust_merges: r.try_get("trust_merges")?,
        pending_commit: r.try_get("pending_commit")?,
        synced_commit: r.try_get("synced_commit")?,
        last_error: r.try_get("last_error")?,
        synced_at: r.try_get("synced_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
        sync_lease: r.try_get("sync_lease")?,
    })
}

fn source_from(x: &AgentSourceWrite, row: &sqlx::postgres::PgRow) -> StoreResult<AgentSource> {
    Ok(AgentSource {
        id: row.try_get("id")?,
        repo: x.repo.clone(),
        path: x.path.clone(),
        reference: x.reference.clone(),
        revision: x.revision.clone(),
        policy: x.policy.clone(),
        mode: x.mode.clone(),
        applies_to: row.try_get("applies_to")?,
        audience: x.audience.clone(),
        live_commit: x.live_commit.clone(),
        seen_commit: x.seen_commit.clone(),
        license: row.try_get("license")?,
        behind_by: row.try_get("behind_by")?,
        behind_of: row.try_get("behind_of")?,
        origin: row.try_get("origin")?,
        auto_install: row.try_get("auto_install")?,
        created_at: row.try_get("created_at")?,
        updated_at: x.now,
    })
}
