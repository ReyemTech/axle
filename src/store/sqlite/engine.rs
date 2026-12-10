//! The delivery engine's work queue (see `store::engine`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::store::{
    EnginePruned, EngineWork, NewEngineWork, PrKey, SnapshotWrite, StoreError, StoreResult,
    StoredSnapshot, WorkEnd,
};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts, uuid_of};

macro_rules! work_cols {
    () => {
        "id, forge, host, repo_path, number, reason, state, not_before, lease_token, \
         lease_until, attempts, requeue, last_error, last_error_class, created_at, updated_at"
    };
}

fn work_from(r: &SqliteRow) -> StoreResult<EngineWork> {
    let lease_until: Option<&str> = r.try_get("lease_until")?;
    Ok(EngineWork {
        id: uuid_of(r.try_get("id")?)?,
        key: PrKey {
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo_path: r.try_get("repo_path")?,
            number: r.try_get("number")?,
        },
        reason: parse_text(r.try_get("reason")?)?,
        state: parse_text(r.try_get("state")?)?,
        not_before: ts::dec(r.try_get("not_before")?)?,
        lease_token: opt_uuid(r, "lease_token")?,
        lease_until: lease_until.map(ts::dec).transpose()?,
        attempts: r.try_get("attempts")?,
        requeue: r.try_get::<i64, _>("requeue")? != 0,
        last_error: r.try_get("last_error")?,
        last_error_class: r.try_get("last_error_class")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn enqueue_engine_work(
        &self,
        w: &NewEngineWork<'_>,
    ) -> StoreResult<EngineWork> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert: the `CASE`s are the dedupe rules. A queued row keeps its backoff unless
        // a nudge lowers it; a leased row only records that it must run again.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_work
                 (scope_id, id, forge, host, repo_path, number, reason, state, not_before,
                  attempts, requeue, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', ?8, 0, 0, ?9, ?9)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 not_before = CASE WHEN excluded.reason = 'nudge'
                                   THEN MIN(engine_work.not_before, excluded.not_before)
                                   ELSE engine_work.not_before END,
                 requeue = CASE WHEN engine_work.state = 'leased' THEN 1
                                ELSE engine_work.requeue END,
                 updated_at = CASE WHEN engine_work.state = 'leased' OR excluded.reason = 'nudge'
                                   THEN excluded.updated_at ELSE engine_work.updated_at END
             RETURNING ",
            work_cols!()
        ))
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.reason.as_str())
        .bind(ts::enc(w.not_before))
        .bind(ts::enc(w.now))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        work_from(&row)
    }

    pub(super) async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<EngineWork>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One guarded statement: the subquery picks the due row with the smallest
        // `not_before`, and the outer `WHERE` re-checks it on the row it updates.
        let row = sqlx::query(concat!(
            "UPDATE engine_work
                SET state = 'leased', lease_token = ?2, lease_until = ?3, updated_at = ?4
              WHERE scope_id = ?1
                AND ((state = 'queued' AND not_before <= ?4)
                     OR (state = 'leased' AND lease_until < ?4))
                AND id = (
                    SELECT e.id FROM engine_work e
                     WHERE e.scope_id = ?1
                       AND ((e.state = 'queued' AND e.not_before <= ?4)
                            OR (e.state = 'leased' AND e.lease_until < ?4))
                     ORDER BY e.not_before, e.id
                     LIMIT 1)
             RETURNING ",
            work_cols!()
        ))
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(ts::enc(now + lease_for))
        .bind(ts::enc(now))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.as_ref().map(work_from).transpose()
    }

    pub(super) async fn finish_engine_work(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        // The write lock is held, so the requeue check and the change see one state.
        let mut tx = self.db.write().await?;
        let n = match end {
            WorkEnd::Done => {
                let again = sqlx::query(
                    "UPDATE engine_work
                        SET state = 'queued', requeue = 0, attempts = 0, last_error = NULL,
                            last_error_class = NULL, lease_token = NULL, lease_until = NULL,
                            updated_at = ?4
                      WHERE scope_id = ?1 AND id = ?2 AND state = 'leased' AND lease_token = ?3
                        AND requeue = 1",
                )
                .bind(in_scope)
                .bind(id.to_string())
                .bind(lease_token.to_string())
                .bind(ts::enc(now))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if again == 1 {
                    1
                } else {
                    sqlx::query(
                        "DELETE FROM engine_work
                          WHERE scope_id = ?1 AND id = ?2 AND state = 'leased'
                            AND lease_token = ?3 AND requeue = 0",
                    )
                    .bind(in_scope)
                    .bind(id.to_string())
                    .bind(lease_token.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                }
            }
            WorkEnd::Retry {
                not_before,
                error_class,
                error,
            } => sqlx::query(
                "UPDATE engine_work
                    SET state = 'queued', requeue = 0, attempts = attempts + 1,
                        not_before = ?4, last_error_class = ?5, last_error = ?6,
                        lease_token = NULL, lease_until = NULL, updated_at = ?7
                  WHERE scope_id = ?1 AND id = ?2 AND state = 'leased' AND lease_token = ?3",
            )
            .bind(in_scope)
            .bind(id.to_string())
            .bind(lease_token.to_string())
            .bind(ts::enc(not_before))
            .bind(error_class)
            .bind(error)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?
            .rows_affected(),
        };
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            work_cols!(),
            " FROM engine_work
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
                AND number = ?5"
        ))
        .bind(in_scope)
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(work_from)
        .transpose()
    }

    pub(super) async fn next_engine_work_due(&self) -> StoreResult<Option<OffsetDateTime>> {
        let in_scope = self.db.scope();
        // Timestamps are fixed-width text, so `MIN` orders them as `claim_engine_work` does.
        let due: Option<String> = sqlx::query_scalar(
            "SELECT MIN(CASE WHEN state = 'queued' THEN not_before ELSE lease_until END)
               FROM engine_work WHERE scope_id = ?1",
        )
        .bind(in_scope)
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        due.as_deref().map(ts::dec).transpose()
    }
}

macro_rules! snapshot_cols {
    () => {
        "forge, host, repo_path, number, head_sha, base_sha, state, draft, ci, merge_state, \
         patch_hash, snapshot, credential, taken_at"
    };
}

fn snapshot_from(r: &SqliteRow) -> StoreResult<StoredSnapshot> {
    let snapshot: &str = r.try_get("snapshot")?;
    Ok(StoredSnapshot {
        key: PrKey {
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo_path: r.try_get("repo_path")?,
            number: r.try_get("number")?,
        },
        head_sha: r.try_get("head_sha")?,
        base_sha: r.try_get("base_sha")?,
        state: r.try_get("state")?,
        draft: r.try_get::<i64, _>("draft")? != 0,
        ci: r.try_get("ci")?,
        merge_state: r.try_get("merge_state")?,
        patch_hash: r.try_get("patch_hash")?,
        snapshot: serde_json::from_str(snapshot)
            .map_err(|e| StoreError::Corrupt(format!("snapshot: {e}")))?,
        credential: r.try_get("credential")?,
        taken_at: ts::dec(r.try_get("taken_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One statement: the `WHERE` on the conflict branch is the rule, so an older
        // observation never replaces a newer one.
        let n = sqlx::query(
            "INSERT INTO pr_snapshots
                 (scope_id, forge, host, repo_path, number, head_sha, base_sha, state, draft,
                  ci, merge_state, patch_hash, snapshot, credential, taken_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 head_sha = excluded.head_sha, base_sha = excluded.base_sha,
                 state = excluded.state, draft = excluded.draft, ci = excluded.ci,
                 merge_state = excluded.merge_state, patch_hash = excluded.patch_hash,
                 snapshot = excluded.snapshot, credential = excluded.credential,
                 taken_at = excluded.taken_at
             WHERE excluded.taken_at >= pr_snapshots.taken_at",
        )
        .bind(in_scope)
        .bind(&s.key.forge)
        .bind(&s.key.host)
        .bind(&s.key.repo_path)
        .bind(s.key.number)
        .bind(s.head_sha)
        .bind(s.base_sha)
        .bind(s.state)
        .bind(i64::from(s.draft))
        .bind(s.ci)
        .bind(s.merge_state)
        .bind(s.patch_hash)
        .bind(s.snapshot.to_string())
        .bind(s.credential)
        .bind(ts::enc(s.taken_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
                AND number = ?5"
        ))
        .bind(in_scope)
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(snapshot_from)
        .transpose()
    }

    pub(super) async fn repo_pr_snapshots(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
              ORDER BY number"
        ))
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(snapshot_from).collect()
    }

    pub(super) async fn prune_engine_log(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<EnginePruned> {
        let in_scope = self.db.scope();
        let batch = i64::from(batch.max(1));
        let mut tx = self.db.write().await?;
        let actions = sqlx::query(
            "DELETE FROM engine_actions WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM engine_actions
                  WHERE scope_id = ?1 AND last_seen_at < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let snapshots = sqlx::query(
            "DELETE FROM pr_snapshots WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM pr_snapshots
                  WHERE scope_id = ?1 AND taken_at < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(EnginePruned { actions, snapshots })
    }
}
