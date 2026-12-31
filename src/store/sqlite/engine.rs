//! The delivery engine's work queue (see `store::engine`).

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::store::{
    ActionOutcome, EngineAction, EngineActionFilter, EngineActionWrite, EngineMark,
    EngineMarkWrite, EnginePruned, EngineWork, NewEngineWork, PrKey, ShadowDiff, ShadowDiffFilter,
    ShadowDiffWrite, SnapshotWrite, StoreError, StoreResult, StoredSnapshot, WorkEnd,
};
use crate::store::{BranchSide, DeliveryMergeWrite};
use crate::store::{
    ENGINE_WORK_LIST_MAX, EngineObservation, NewEngineObservation, ObservationTally,
    RepoSnapshotCount, Source, cut_observation_error,
};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts, uuid_of};

/// When snapshot `s` was read (`read_started_at` in its JSON, else `taken_at`) in the
/// fixed-width `ts::enc` text (microseconds, `Z`), so it orders as text against `gone_at`
/// without losing precision. The JSON's RFC 3339 is UTC (`Z`) with 0-9 fraction digits.
macro_rules! read_start {
    () => {
        "(SELECT substr(x, 1, 19) || '.' || substr(CASE WHEN substr(x, 20, 1) = '.' \
           THEN substr(x, 21, instr(x, 'Z') - 21) ELSE '' END || '000000', 1, 6) || 'Z' \
           FROM (SELECT COALESCE(json_extract(s.snapshot, '$.read_started_at'), s.taken_at) AS x))"
    };
}

macro_rules! work_cols {
    () => {
        "id, forge, host, repo_path, number, reason, priority, origin, origin_detail, state, \
         not_before, lease_token, lease_until, attempts, requeue, last_error, last_error_class, \
         created_at, updated_at"
    };
}

/// The `origin`, `origin_detail` and `reads` columns of an observation or action row.
fn source_from(r: &SqliteRow) -> StoreResult<Option<Source>> {
    Source::from_columns(
        r.try_get("origin")?,
        r.try_get("origin_detail")?,
        r.try_get("reads")?,
    )
    .map_err(StoreError::Corrupt)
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
        priority: r.try_get("priority")?,
        origin: parse_text(r.try_get("origin")?)?,
        origin_detail: r.try_get("origin_detail")?,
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

/// Inserts the snapshot row of `s.key` only when there is none; whether it wrote.
async fn insert_snapshot(
    c: &mut SqliteConnection,
    in_scope: &str,
    s: &SnapshotWrite<'_>,
) -> StoreResult<bool> {
    let n = sqlx::query(
        "INSERT INTO pr_snapshots
             (scope_id, forge, host, repo_path, number, head_sha, base_sha, state, draft,
              ci, merge_state, patch_hash, snapshot, credential, taken_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT (scope_id, forge, host, repo_path, number) DO NOTHING",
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
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// Replaces the snapshot row of `s.key` while its `revision` is `expected_revision`;
/// whether it wrote.
async fn replace_snapshot(
    c: &mut SqliteConnection,
    in_scope: &str,
    s: &SnapshotWrite<'_>,
    expected_revision: i64,
) -> StoreResult<bool> {
    // One statement: the `revision` in the `WHERE` is the rule, so of two writers that
    // read the same revision exactly one wins.
    let n = sqlx::query(
        "UPDATE pr_snapshots
            SET head_sha = ?6, base_sha = ?7, state = ?8, draft = ?9, ci = ?10,
                merge_state = ?11, patch_hash = ?12, snapshot = ?13, credential = ?14,
                taken_at = ?15, revision = revision + 1
          WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
            AND number = ?5 AND revision = ?16",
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
    .bind(expected_revision)
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(n == 1)
}

impl SqliteStore {
    pub(super) async fn enqueue_engine_work(
        &self,
        w: &NewEngineWork<'_>,
    ) -> StoreResult<EngineWork> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert: the `CASE`s are the dedupe rules. A queued row keeps its backoff unless
        // a nudge lowers it; a leased row records that it must run again, at the time the first
        // request since the claim asked for (a later nudge lowers it). A queued row
        // keeps the highest priority (and its origin) asked for. A leased row keeps the
        // running attempt's (a lease that runs out is claimed again at it) and gathers the
        // highest asked for since the claim in `next_*`, which the finish applies.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_work
                 (scope_id, id, forge, host, repo_path, number, reason, priority, origin,
                  origin_detail, state, not_before, attempts, requeue, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?10, ?11, ?12, 'queued', ?8, 0, 0, ?9, ?9)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 priority = CASE WHEN engine_work.state = 'leased' THEN engine_work.priority
                                 ELSE MAX(engine_work.priority, excluded.priority) END,
                 origin = CASE WHEN engine_work.state = 'queued'
                                    AND excluded.priority >= engine_work.priority
                               THEN excluded.origin ELSE engine_work.origin END,
                 origin_detail = CASE WHEN engine_work.state = 'queued'
                                           AND excluded.priority >= engine_work.priority
                                      THEN excluded.origin_detail
                                      ELSE engine_work.origin_detail END,
                 next_priority = CASE WHEN engine_work.state = 'leased'
                                      THEN MAX(COALESCE(engine_work.next_priority, -1),
                                                excluded.priority)
                                      ELSE engine_work.next_priority END,
                 next_origin = CASE WHEN engine_work.state = 'leased'
                                         AND excluded.priority
                                             >= COALESCE(engine_work.next_priority, -1)
                                    THEN excluded.origin ELSE engine_work.next_origin END,
                 next_origin_detail = CASE WHEN engine_work.state = 'leased'
                                                AND excluded.priority
                                                    >= COALESCE(engine_work.next_priority, -1)
                                           THEN excluded.origin_detail
                                           ELSE engine_work.next_origin_detail END,
                 not_before = CASE WHEN engine_work.state = 'leased' AND NOT engine_work.requeue
                                   THEN excluded.not_before
                                   WHEN excluded.reason = 'nudge'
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
        .bind(w.origin.priority())
        .bind(w.origin.as_str())
        .bind(w.origin_detail)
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
        // One guarded statement: the subquery picks the due row with the highest priority,
        // then the smallest `not_before`, and the outer `WHERE` re-checks it on the row it
        // updates.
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
                     ORDER BY e.priority DESC, e.not_before, e.id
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
        self.finish_engine_work_logged(id, lease_token, end, now, None)
            .await
    }

    /// `finish_engine_work`, and, when the finish applies, `log` in the same transaction.
    pub(super) async fn finish_engine_work_logged(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
        log: Option<&NewEngineObservation<'_>>,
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
                            updated_at = ?4,
                            priority = COALESCE(next_priority, priority),
                            origin = COALESCE(next_origin, origin),
                            origin_detail = CASE WHEN next_origin IS NULL THEN origin_detail
                                                 ELSE next_origin_detail END,
                            next_priority = NULL, next_origin = NULL,
                            next_origin_detail = NULL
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
                // Work queued meanwhile at a higher priority than the failed attempt's takes
                // its place and keeps its own schedule (a nudge's: now).
                "UPDATE engine_work
                    SET state = 'queued', requeue = 0, attempts = attempts + 1,
                        not_before = CASE WHEN COALESCE(next_priority, -1) > priority
                                          THEN MIN(not_before, ?4) ELSE ?4 END,
                        last_error_class = ?5, last_error = ?6,
                        lease_token = NULL, lease_until = NULL, updated_at = ?7,
                        priority = MAX(priority, COALESCE(next_priority, -1)),
                        origin = CASE WHEN COALESCE(next_priority, -1) > priority
                                      THEN next_origin ELSE origin END,
                        origin_detail = CASE WHEN COALESCE(next_priority, -1) > priority
                                             THEN next_origin_detail ELSE origin_detail END,
                        next_priority = NULL, next_origin = NULL, next_origin_detail = NULL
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
        if n == 1
            && let Some(o) = log
        {
            observation_insert(in_scope, o).execute(&mut *tx).await?;
        }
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
         patch_hash, snapshot, credential, taken_at, revision"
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
        revision: r.try_get("revision")?,
    })
}

impl SqliteStore {
    pub(super) async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One statement: the `WHERE` on the conflict branch is the rule, so an older
        // observation never replaces a newer one. Every write bumps `revision`, so a patch
        // read before it fails its compare-and-swap (`replace_pr_snapshot`).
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
                 taken_at = excluded.taken_at, revision = pr_snapshots.revision + 1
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

    pub(super) async fn insert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        self.write_pr_snapshot_merge(s, None, None).await
    }

    pub(super) async fn replace_pr_snapshot(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: i64,
    ) -> StoreResult<bool> {
        self.write_pr_snapshot_merge(s, Some(expected_revision), None)
            .await
    }

    pub(super) async fn write_pr_snapshot_merge(
        &self,
        s: &SnapshotWrite<'_>,
        expected_revision: Option<i64>,
        merge: Option<&DeliveryMergeWrite<'_>>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let wrote = match expected_revision {
            None => insert_snapshot(&mut tx, in_scope, s).await?,
            Some(rev) => replace_snapshot(&mut tx, in_scope, s, rev).await?,
        };
        if !wrote {
            // A lost write records nothing: the winner records its own merge.
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(w) = merge {
            super::delivery_merges::record_merge(&mut tx, in_scope, w).await?;
        }
        tx.commit().await?;
        Ok(true)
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

    pub(super) async fn pr_snapshots(&self, keys: &[PrKey]) -> StoreResult<Vec<StoredSnapshot>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<(&str, &str, &str, i64)> = keys
            .iter()
            .map(|k| {
                (
                    k.forge.as_str(),
                    k.host.as_str(),
                    k.repo_path.as_str(),
                    k.number,
                )
            })
            .collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE scope_id = ?1 AND (forge, host, repo_path, number) IN (
                    SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                           json_extract(value, '$[2]'), json_extract(value, '$[3]')
                      FROM json_each(?2))
              ORDER BY forge, host, repo_path, number"
        ))
        .bind(self.db.scope())
        .bind(serde_json::to_string(&list).expect("keys serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(snapshot_from).collect()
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

    pub(super) async fn mark_pr_gone(&self, key: &PrKey, at: OffsetDateTime) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(concat!(
            "INSERT INTO pr_gone (scope_id, forge, host, repo_path, number, gone_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
              WHERE NOT EXISTS (
                  SELECT 1 FROM pr_snapshots s
                   WHERE s.scope_id = ?1 AND s.forge = ?2 AND s.host = ?3
                     AND s.repo_path = ?4 AND s.number = ?5 AND ",
            read_start!(),
            " >= ?6)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 gone_at = excluded.gone_at
             WHERE excluded.gone_at > pr_gone.gone_at"
        ))
        .bind(in_scope)
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .bind(ts::enc(at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn clear_found_prs(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query(concat!(
            "DELETE FROM pr_gone
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
                AND EXISTS (
                    SELECT 1 FROM pr_snapshots s
                     WHERE s.scope_id = ?1 AND s.scope_id = pr_gone.scope_id
                       AND s.forge = pr_gone.forge AND s.host = pr_gone.host
                       AND s.repo_path = pr_gone.repo_path AND s.number = pr_gone.number
                       AND ",
            read_start!(),
            " >= pr_gone.gone_at)"
        ))
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn repo_prs_gone(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<(i64, OffsetDateTime)>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT number, gone_at FROM pr_gone
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
              ORDER BY number",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("number")?, ts::dec(r.try_get("gone_at")?)?)))
            .collect()
    }

    pub(super) async fn open_snapshots_by_branch(
        &self,
        forge: &str,
        host: &str,
        repo_path: &str,
        branch: &str,
        side: BranchSide,
    ) -> StoreResult<Vec<StoredSnapshot>> {
        let in_scope = self.db.scope();
        // Each expression is its index's (`pr_snapshots_open_head`, `pr_snapshots_open_base`),
        // word for word.
        macro_rules! by {
            ($path:literal, $same:literal) => {
                concat!(
                    "SELECT ",
                    snapshot_cols!(),
                    " FROM pr_snapshots
                      WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
                        AND json_extract(snapshot, '",
                    $path,
                    "') = ?5
                        AND state = 'open'",
                    $same,
                    "
                        AND taken_at >= COALESCE((
                            SELECT o.started_at FROM engine_observations o
                             WHERE o.scope_id = ?1 AND o.forge = ?2 AND o.host = ?3
                               AND o.repo_path = ?4 AND o.number = 0
                               AND o.outcome = 'ok' AND o.truncated = 0
                             ORDER BY o.finished_at DESC, o.id DESC
                             LIMIT 1), taken_at)
                      ORDER BY number DESC"
                )
            };
        }
        let sql = match side {
            // A parent's head must be in this repository (a fork's branch only shares the
            // name); a child on a branch here can come from anywhere.
            BranchSide::Head => by!(
                "$.change.source_branch",
                " AND json_extract(snapshot, '$.change.cross_repository') = 0"
            ),
            BranchSide::Base => by!("$.change.target_branch", ""),
        };
        let rows = sqlx::query(sql)
            .bind(in_scope)
            .bind(forge)
            .bind(host)
            .bind(repo_path)
            .bind(branch)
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
                  WHERE scope_id = ?1 AND last_seen_at < ?2
                    AND NOT EXISTS (
                        SELECT 1 FROM engine_sends e
                         WHERE e.scope_id = ?1 AND e.scope_id = engine_actions.scope_id
                           AND e.send_key = engine_actions.idempotency_key
                           AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                           AND e.state IN ('sending', 'failed'))
                  LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let snapshots = sqlx::query(
            "DELETE FROM pr_snapshots WHERE scope_id = ?1 AND rowid IN (
                 SELECT s.rowid FROM pr_snapshots s
                  WHERE s.scope_id = ?1 AND s.taken_at < ?2
                    AND NOT (s.state = 'merged' AND EXISTS (
                        SELECT 1 FROM task_prs p
                        JOIN tasks t ON t.id = p.task_id AND t.scope_id = ?1
                          AND t.scope_id = p.scope_id
                        JOIN project_delivery d
                          ON d.project_id = t.project_id AND d.scope_id = ?1
                          AND d.scope_id = t.scope_id
                        WHERE p.scope_id = ?1 AND p.scope_id = s.scope_id AND p.number = s.number
                          AND lower(p.repo) = lower(s.repo_path)
                          AND t.status <> 'cancelled'
                          AND ((t.status <> 'done' OR t.updated_at >= ?2) OR EXISTS (
                              SELECT 1 FROM engine_sends e
                               WHERE e.scope_id = ?1 AND e.scope_id = s.scope_id AND e.task_id = t.id
                                 AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                                 AND e.state IN ('sending', 'failed')))
                          AND d.github_enabled = 1 AND d.repo IS NOT NULL
                          AND lower(d.repo) = lower(p.repo) AND d.stages <> '[]'
                          AND (
                              COALESCE(CASE t.delivery_stage
                                  WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                  WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END, 0)
                                < CASE (
                                    SELECT stage.value FROM json_each(d.stages) AS stage
                                     ORDER BY CAST(stage.key AS INTEGER) DESC LIMIT 1)
                                  WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                  WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END
                              OR EXISTS (
                                  SELECT 1 FROM engine_sends e
                                   WHERE e.scope_id = ?1 AND e.scope_id = s.scope_id
                                     AND e.task_id = t.id
                                     AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                                     AND e.state IN ('sending', 'failed'))
                              OR EXISTS (
                                  SELECT 1 FROM engine_marks am
                                   WHERE am.scope_id = ?1 AND am.scope_id = s.scope_id
                                     AND lower(am.repo_path) = lower(p.repo)
                                     AND am.number = p.number
                                     AND lower(am.head_sha) = lower(s.head_sha)
                                     AND am.rule = 'auto_merge_request'
                                     AND COALESCE(json_extract(am.detail, '$.audited'), 0) <> 1)
                          )
                    ))
                    AND NOT EXISTS (
                        SELECT 1 FROM engine_marks m
                        JOIN engine_marks o ON o.scope_id = ?1 AND o.scope_id = m.scope_id
                          AND o.forge = m.forge AND o.host = m.host
                          AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                          AND o.head_sha = 'stack_order'
                        JOIN tasks ot ON ot.scope_id = ?1 AND ot.scope_id = o.scope_id
                          AND ot.id = json_extract(o.detail, '$.task')
                         WHERE m.scope_id = ?1 AND m.scope_id = s.scope_id AND m.number = s.number
                           AND lower(m.repo_path) = lower(s.repo_path)
                           AND m.head_sha IN ('stack_order', 'stack_order_member')
                           AND m.rule LIKE 'stack_order:%'
                           AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                             OR (m.head_sha = 'stack_order_member'
                                 AND CAST(o.number AS TEXT) = CAST(
                                     json_extract(m.detail, '$.parent') AS TEXT)))
                           AND COALESCE(json_extract(o.detail, '$.closed'), 0) <> 1
                           AND (ot.status NOT IN ('done', 'cancelled')
                             OR COALESCE(json_extract(o.detail, '$.closing'), 0) = 1))
                  LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let shadow_diffs = sqlx::query(
            "DELETE FROM engine_shadow_diffs WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM engine_shadow_diffs
                  WHERE scope_id = ?1 AND last_seen_at < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let observations = sqlx::query(
            "DELETE FROM engine_observations WHERE scope_id = ?1 AND rowid IN (
                 SELECT rowid FROM engine_observations
                  WHERE scope_id = ?1 AND finished_at < ?2 LIMIT ?3)",
        )
        .bind(in_scope)
        .bind(ts::enc(before))
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(EnginePruned {
            actions,
            snapshots,
            shadow_diffs,
            observations,
        })
    }
}

macro_rules! action_cols {
    () => {
        "id, forge, host, repo_path, number, head_sha, rule, task_id, decision, action_kind, \
         idempotency_key, reason, mode, outcome, error_class, credential, detail, \
         first_seen_at, last_seen_at, seen_count, finished_at, origin, origin_detail, reads"
    };
}

fn key_from(r: &SqliteRow) -> StoreResult<PrKey> {
    Ok(PrKey {
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        repo_path: r.try_get("repo_path")?,
        number: r.try_get("number")?,
    })
}

fn json_of(r: &SqliteRow, col: &str) -> StoreResult<serde_json::Value> {
    let text: &str = r.try_get(col)?;
    serde_json::from_str(text).map_err(|e| StoreError::Corrupt(format!("{col}: {e}")))
}

fn opt_ts(r: &SqliteRow, col: &str) -> StoreResult<Option<OffsetDateTime>> {
    let v: Option<&str> = r.try_get(col)?;
    v.map(ts::dec).transpose()
}

fn action_from(r: &SqliteRow) -> StoreResult<EngineAction> {
    Ok(EngineAction {
        id: uuid_of(r.try_get("id")?)?,
        key: key_from(r)?,
        head_sha: r.try_get("head_sha")?,
        rule: r.try_get("rule")?,
        task_id: opt_uuid(r, "task_id")?,
        decision: parse_text(r.try_get("decision")?)?,
        action_kind: r.try_get("action_kind")?,
        idempotency_key: r.try_get("idempotency_key")?,
        reason: r.try_get("reason")?,
        mode: parse_text(r.try_get("mode")?)?,
        outcome: parse_text(r.try_get("outcome")?)?,
        error_class: r.try_get("error_class")?,
        credential: r.try_get("credential")?,
        detail: json_of(r, "detail")?,
        first_seen_at: ts::dec(r.try_get("first_seen_at")?)?,
        last_seen_at: ts::dec(r.try_get("last_seen_at")?)?,
        seen_count: r.try_get("seen_count")?,
        finished_at: opt_ts(r, "finished_at")?,
        source: source_from(r)?,
    })
}

macro_rules! diff_cols {
    () => {
        "id, forge, host, repo_path, number, head_sha, rule, task_id, verdict, \
         engine_decision, engine_reason, old_reason, engine_kind, old_kind, engine_action_id, \
         first_seen_at, last_seen_at, seen_count"
    };
}

fn diff_from(r: &SqliteRow) -> StoreResult<ShadowDiff> {
    Ok(ShadowDiff {
        id: uuid_of(r.try_get("id")?)?,
        key: key_from(r)?,
        head_sha: r.try_get("head_sha")?,
        rule: r.try_get("rule")?,
        task_id: opt_uuid(r, "task_id")?,
        verdict: parse_text(r.try_get("verdict")?)?,
        engine_decision: parse_text(r.try_get("engine_decision")?)?,
        engine_reason: r.try_get("engine_reason")?,
        old_reason: r.try_get("old_reason")?,
        engine_kind: r.try_get("engine_kind")?,
        old_kind: r.try_get("old_kind")?,
        engine_action_id: opt_uuid(r, "engine_action_id")?,
        decided_at: None,
        first_seen_at: ts::dec(r.try_get("first_seen_at")?)?,
        last_seen_at: ts::dec(r.try_get("last_seen_at")?)?,
        seen_count: r.try_get("seen_count")?,
    })
}

impl SqliteStore {
    pub(super) async fn record_engine_action(
        &self,
        w: &EngineActionWrite<'_>,
    ) -> StoreResult<EngineAction> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The write lock is held, so the newest-row check and the change see one state.
        let bumped = sqlx::query(concat!(
            "UPDATE engine_actions
                SET last_seen_at = ?14, seen_count = seen_count + 1,
                    origin = COALESCE(?18, origin),
                    origin_detail = CASE WHEN ?18 IS NULL THEN origin_detail ELSE ?19 END,
                    reads = CASE WHEN ?18 IS NULL THEN reads ELSE ?20 END
              WHERE scope_id = ?1 AND id = (
                    SELECT e.id FROM engine_actions e
                     WHERE e.scope_id = ?1 AND e.forge = ?2 AND e.host = ?3
                       AND e.repo_path = ?4 AND e.number = ?5 AND e.head_sha = ?6
                       AND e.rule = ?7 AND e.task_id IS ?17
                     ORDER BY e.first_seen_at DESC, e.id DESC LIMIT 1)
                AND decision = ?8 AND action_kind IS ?9 AND idempotency_key IS ?10
                AND reason = ?11 AND mode = ?12 AND outcome = ?13 AND error_class IS ?15
                AND credential IS ?16
             RETURNING ",
            action_cols!()
        ))
        .bind(in_scope)
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.head_sha)
        .bind(w.rule)
        .bind(w.decision.as_str())
        .bind(w.action_kind)
        .bind(w.idempotency_key)
        .bind(w.reason)
        .bind(w.mode.as_str())
        .bind(w.outcome.as_str())
        .bind(ts::enc(w.now))
        .bind(w.error_class)
        .bind(w.credential)
        .bind(w.task_id.map(|t| t.to_string()))
        .bind(w.source.map(|s| s.origin.as_str()))
        .bind(w.source.and_then(|s| s.detail.as_deref()))
        .bind(w.source.map(Source::reads_text))
        .fetch_optional(&mut *tx)
        .await?;
        let row = match bumped {
            Some(row) => row,
            None => {
                let finished = (w.outcome != ActionOutcome::Pending).then(|| ts::enc(w.now));
                sqlx::query(concat!(
                    "INSERT INTO engine_actions
                         (scope_id, id, forge, host, repo_path, number, head_sha, rule, task_id,
                          decision, action_kind, idempotency_key, reason, mode, outcome,
                          error_class, credential, detail, first_seen_at, last_seen_at,
                          seen_count, finished_at, origin, origin_detail, reads)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                             ?16, ?17, ?18, ?19, ?19, 1, ?20, ?21, ?22, ?23)
                     RETURNING ",
                    action_cols!()
                ))
                .bind(in_scope)
                .bind(Uuid::now_v7().to_string())
                .bind(&w.key.forge)
                .bind(&w.key.host)
                .bind(&w.key.repo_path)
                .bind(w.key.number)
                .bind(w.head_sha)
                .bind(w.rule)
                .bind(w.task_id.map(|t| t.to_string()))
                .bind(w.decision.as_str())
                .bind(w.action_kind)
                .bind(w.idempotency_key)
                .bind(w.reason)
                .bind(w.mode.as_str())
                .bind(w.outcome.as_str())
                .bind(w.error_class)
                .bind(w.credential)
                .bind(w.detail.to_string())
                .bind(ts::enc(w.now))
                .bind(finished)
                .bind(w.source.map(|s| s.origin.as_str()))
                .bind(w.source.and_then(|s| s.detail.as_deref()))
                .bind(w.source.map(Source::reads_text))
                .fetch_one(&mut *tx)
                .await?
            }
        };
        tx.commit().await?;
        action_from(&row)
    }

    pub(super) async fn engine_action_done(&self, idempotency_key: &str) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM engine_actions
              WHERE scope_id = ?1 AND idempotency_key = ?2 AND outcome = 'done'",
        )
        .bind(in_scope)
        .bind(idempotency_key)
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(n > 0)
    }

    pub(super) async fn list_engine_actions(
        &self,
        f: &EngineActionFilter,
    ) -> StoreResult<Vec<EngineAction>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            action_cols!(),
            " FROM engine_actions
              WHERE scope_id = ?1
                AND (?2 IS NULL OR repo_path = ?2) AND (?3 IS NULL OR number = ?3)
                AND (?4 IS NULL OR head_sha = ?4) AND (?5 IS NULL OR rule = ?5)
                AND (?6 IS NULL OR outcome = ?6) AND (?7 IS NULL OR credential = ?7)
                AND (?8 IS NULL OR task_id = ?8)
                AND (?11 IS NULL OR origin = ?11
                     OR (',' || COALESCE(reads, '') || ',') LIKE ('%,' || ?11 || ',%'))
                AND (?9 OR NOT (decision = 'skip' AND
                     (reason LIKE 'PR is merged%' OR reason LIKE 'PR is closed%' OR
                      reason LIKE 'PR was closed without merging%')))
                AND (?12 IS NULL OR idempotency_key = ?12)
                AND (?13 IS NULL OR first_seen_at < ?13 OR (first_seen_at = ?13 AND id < ?14))
              ORDER BY first_seen_at DESC, id DESC
              LIMIT ?10"
        ))
        .bind(in_scope)
        .bind(f.repo_path.as_deref())
        .bind(f.number)
        .bind(f.head_sha.as_deref())
        .bind(f.rule.as_deref())
        .bind(f.outcome.map(ActionOutcome::as_str))
        .bind(f.credential.as_deref())
        .bind(f.task_id.map(|t| t.to_string()))
        .bind(f.include_terminal_skips)
        .bind(f.row_limit())
        .bind(f.source.as_deref())
        .bind(f.idempotency_key.as_deref())
        .bind(f.before.map(|(t, _)| ts::enc(t)))
        .bind(f.before.map(|(_, id)| id.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(action_from).collect()
    }

    pub(super) async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::EngineDequeueReasonCount>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query_as::<_, (Option<String>, i64)>(
            "WITH ranked_removals AS (
                 SELECT CASE WHEN json_type(detail, '$.reason') = 'text'
                             THEN json_extract(detail, '$.reason') END AS structured_reason,
                        first_seen_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY idempotency_key ORDER BY first_seen_at ASC, id ASC
                        ) AS observation
                   FROM engine_actions
                  WHERE scope_id = ?1 AND rule = 'dequeue_note'
                    AND action_kind = 'note_dequeued' AND idempotency_key IS NOT NULL
             )
             SELECT structured_reason, COUNT(*) AS count
               FROM ranked_removals
              WHERE observation = 1 AND first_seen_at >= ?2
              GROUP BY structured_reason",
        )
        .bind(in_scope)
        .bind(ts::enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(reason, count)| crate::store::EngineDequeueReasonCount { reason, count })
            .collect())
    }

    pub(super) async fn repeated_dequeues_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::RepeatedDequeue>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "WITH removals AS (
                 SELECT task_id, forge, host, repo_path, number, head_sha, idempotency_key,
                        COALESCE(strftime('%Y-%m-%dT%H:%M:%f', json_extract(detail, '$.at')) || '000Z', first_seen_at) AS removed_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY forge, host, repo_path, number, idempotency_key
                            ORDER BY first_seen_at ASC, id ASC
                        ) AS observation
                   FROM engine_actions
                  WHERE scope_id = ?1 AND rule = 'dequeue_note'
                    AND action_kind = 'note_dequeued' AND idempotency_key IS NOT NULL
             )
             SELECT r.task_id, r.forge, r.host, r.repo_path, r.number, r.head_sha,
                    COUNT(DISTINCT r.idempotency_key) AS event_count,
                    MAX(r.removed_at) AS latest_at
               FROM removals r
               JOIN task_prs p ON p.task_id = r.task_id AND p.scope_id = ?1
                    AND p.repo = r.repo_path AND p.number = r.number AND p.head_sha = r.head_sha
              WHERE r.observation = 1 AND r.removed_at >= ?2
              GROUP BY r.task_id, r.forge, r.host, r.repo_path, r.number, r.head_sha
             HAVING COUNT(DISTINCT r.idempotency_key) >= 2",
        )
        .bind(in_scope)
        .bind(ts::enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(crate::store::RepeatedDequeue {
                    task_id: uuid_of(row.try_get("task_id")?)?,
                    key: PrKey {
                        forge: row.try_get("forge")?,
                        host: row.try_get("host")?,
                        repo_path: row.try_get("repo_path")?,
                        number: row.try_get("number")?,
                    },
                    head_sha: row.try_get("head_sha")?,
                    count: row.try_get("event_count")?,
                    latest_at: ts::dec(&row.try_get::<String, _>("latest_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn latest_engine_actions_for_task(
        &self,
        task: Uuid,
    ) -> StoreResult<Vec<EngineAction>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            action_cols!(),
            " FROM (SELECT e.*, ROW_NUMBER() OVER (
                        PARTITION BY e.forge, e.host, e.repo_path, e.number, e.rule
                        ORDER BY e.last_seen_at DESC, e.id DESC) AS n_row
                      FROM engine_actions e
                     WHERE e.scope_id = ?1 AND e.task_id = ?2)
              WHERE n_row = 1
              ORDER BY forge, host, repo_path, number, rule"
        ))
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(action_from).collect()
    }

    pub(super) async fn put_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "INSERT INTO engine_marks
                 (scope_id, id, forge, host, repo_path, number, head_sha, rule, detail,
                  created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO NOTHING",
        )
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(m.detail.to_string())
        .bind(ts::enc(m.now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn put_engine_mark_and_enqueue(
        &self,
        marks: &[EngineMarkWrite<'_>],
        w: &NewEngineWork<'_>,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        for m in marks {
            sqlx::query(
                "INSERT INTO engine_marks
                     (scope_id, id, forge, host, repo_path, number, head_sha, rule, detail, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule)
                 DO UPDATE SET detail = excluded.detail",
            )
            .bind(in_scope)
            .bind(Uuid::now_v7().to_string())
            .bind(&m.key.forge)
            .bind(&m.key.host)
            .bind(&m.key.repo_path)
            .bind(m.key.number)
            .bind(m.head_sha)
            .bind(m.rule)
            .bind(m.detail.to_string())
            .bind(ts::enc(m.now))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO engine_work
                 (scope_id, id, forge, host, repo_path, number, reason, priority, origin,
                  origin_detail, state, not_before, attempts, requeue, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?10, ?11, ?12, 'queued', ?8, 0, 0, ?9, ?9)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 priority = CASE WHEN engine_work.state = 'leased' THEN engine_work.priority
                                 ELSE MAX(engine_work.priority, excluded.priority) END,
                 origin = CASE WHEN engine_work.state = 'queued'
                                    AND excluded.priority >= engine_work.priority
                               THEN excluded.origin ELSE engine_work.origin END,
                 origin_detail = CASE WHEN engine_work.state = 'queued'
                                           AND excluded.priority >= engine_work.priority
                                      THEN excluded.origin_detail ELSE engine_work.origin_detail END,
                 next_priority = CASE WHEN engine_work.state = 'leased'
                                      THEN MAX(COALESCE(engine_work.next_priority, -1), excluded.priority)
                                      ELSE engine_work.next_priority END,
                 next_origin = CASE WHEN engine_work.state = 'leased'
                                         AND excluded.priority >= COALESCE(engine_work.next_priority, -1)
                                    THEN excluded.origin ELSE engine_work.next_origin END,
                 next_origin_detail = CASE WHEN engine_work.state = 'leased'
                                                AND excluded.priority >= COALESCE(engine_work.next_priority, -1)
                                           THEN excluded.origin_detail ELSE engine_work.next_origin_detail END,
                 not_before = CASE WHEN engine_work.state = 'leased' AND NOT engine_work.requeue
                                   THEN excluded.not_before
                                   WHEN excluded.reason = 'nudge'
                                   THEN MIN(engine_work.not_before, excluded.not_before)
                                   ELSE engine_work.not_before END,
                 requeue = CASE WHEN engine_work.state = 'leased' THEN 1 ELSE engine_work.requeue END,
                 updated_at = CASE WHEN engine_work.state = 'leased' OR excluded.reason = 'nudge'
                                   THEN excluded.updated_at ELSE engine_work.updated_at END",
        )
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.reason.as_str())
        .bind(ts::enc(w.not_before))
        .bind(ts::enc(w.now))
        .bind(w.origin.priority())
        .bind(w.origin.as_str())
        .bind(w.origin_detail)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn put_engine_mark_capped(
        &self,
        m: &EngineMarkWrite<'_>,
        rules: &[&str],
        cap: i64,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let rules = serde_json::json!(rules).to_string();
        // One statement under SQLite's single writer: the count and the insert see one state.
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "INSERT INTO engine_marks
                 (scope_id, id, forge, host, repo_path, number, head_sha, rule, detail,
                  created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
              WHERE (SELECT count(*) FROM engine_marks
                      WHERE scope_id = ?1 AND forge = ?3 AND host = ?4 AND repo_path = ?5
                        AND number = ?6 AND rule IN (SELECT value FROM json_each(?11))
                        AND head_sha LIKE 'round:%' AND head_sha NOT LIKE '%:create%') < ?12
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO NOTHING",
        )
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(m.detail.to_string())
        .bind(ts::enc(m.now))
        .bind(rules)
        .bind(cap)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn update_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let detail = m.detail.to_string();
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "UPDATE engine_marks SET detail = ?2
              WHERE scope_id = ?1 AND forge = ?3 AND host = ?4 AND repo_path = ?5
                AND number = ?6 AND head_sha = ?7 AND rule = ?8 AND detail <> ?2",
        )
        .bind(in_scope)
        .bind(&detail)
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn merge_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let patch = crate::store::engine_mark_patch(m.detail).to_string();
        let mut tx = self.db.write().await?;
        // One statement: the members set are merged into the row as it is at the write
        // (`json_patch` keeps every member the patch does not name; a non-object detail is
        // replaced), so a change to another member made meanwhile stays.
        sqlx::query(
            "INSERT INTO engine_marks
                 (scope_id, id, forge, host, repo_path, number, head_sha, rule, detail,
                  created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO UPDATE
                 SET detail = json_patch(engine_marks.detail, excluded.detail)",
        )
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(&patch)
        .bind(ts::enc(m.now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn engine_marks(&self, key: &PrKey) -> StoreResult<Vec<EngineMark>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND repo_path = ?4
                AND number = ?5
              ORDER BY created_at, id",
        )
        .bind(in_scope)
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: json_of(r, "detail")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn engine_marks_of(&self, keys: &[PrKey]) -> StoreResult<Vec<EngineMark>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<(&str, &str, &str, i64)> = keys
            .iter()
            .map(|k| {
                (
                    k.forge.as_str(),
                    k.host.as_str(),
                    k.repo_path.as_str(),
                    k.number,
                )
            })
            .collect();
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE scope_id = ?1 AND (forge, host, repo_path, number) IN (
                    SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                           json_extract(value, '$[2]'), json_extract(value, '$[3]')
                      FROM json_each(?2))
              ORDER BY created_at, id",
        )
        .bind(self.db.scope())
        .bind(serde_json::to_string(&list).expect("keys serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: json_of(r, "detail")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn latest_engine_actions_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineAction>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let in_scope = self.db.scope();
        // Each PR as a `[forge, host, repo, number]` array, so the read can use the
        // `engine_actions_pr` index column by column.
        let wanted = serde_json::Value::from(
            keys.iter()
                .map(|k| serde_json::json!([k.forge, k.host, k.repo_path, k.number]))
                .collect::<Vec<_>>(),
        )
        .to_string();
        let rows = sqlx::query(concat!(
            "SELECT ",
            action_cols!(),
            " FROM (SELECT e.*, ROW_NUMBER() OVER (
                        PARTITION BY e.forge, e.host, e.repo_path, e.number
                        ORDER BY e.last_seen_at DESC, e.id DESC) AS n_row
                      FROM engine_actions e
                     WHERE e.scope_id = ?1 AND e.rule = ?2
                       AND (e.forge, e.host, e.repo_path, e.number) IN (
                           SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                                  json_extract(value, '$[2]'), json_extract(value, '$[3]')
                             FROM json_each(?3)))
              WHERE n_row = 1
              ORDER BY forge, host, repo_path, number"
        ))
        .bind(in_scope)
        .bind(rule)
        .bind(wanted)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(action_from).collect()
    }

    pub(super) async fn engine_marks_of_rule(
        &self,
        rule: &str,
        keys: &[PrKey],
    ) -> StoreResult<Vec<EngineMark>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let in_scope = self.db.scope();
        // Each PR as one `forge host repo number` word, matched against a JSON array.
        let wanted = serde_json::Value::from(
            keys.iter()
                .map(|k| format!("{} {} {} {}", k.forge, k.host, k.repo_path, k.number))
                .collect::<Vec<_>>(),
        )
        .to_string();
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE scope_id = ?1 AND rule = ?2
                AND (forge || ' ' || host || ' ' || repo_path || ' ' || number)
                    IN (SELECT value FROM json_each(?3))
              ORDER BY created_at, id",
        )
        .bind(in_scope)
        .bind(rule)
        .bind(wanted)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: json_of(r, "detail")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn live_task_marks(
        &self,
        rule: &str,
        forge: &str,
        host: &str,
        repo_path: &str,
    ) -> StoreResult<Vec<EngineMark>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT m.forge, m.host, m.repo_path, m.number, m.head_sha, m.rule, m.detail,
                    m.created_at
               FROM engine_marks m
               JOIN tasks t ON t.scope_id = ?1 AND t.id = json_extract(m.detail, '$.task')
              WHERE m.scope_id = ?1 AND m.rule = ?2 AND m.forge = ?3 AND m.host = ?4
                AND m.repo_path = ?5 AND t.status NOT IN ('done', 'cancelled')
              ORDER BY m.created_at, m.id",
        )
        .bind(in_scope)
        .bind(rule)
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: json_of(r, "detail")?,
                    created_at: ts::dec(r.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn ended_followup_prs(
        &self,
    ) -> StoreResult<Vec<(crate::domain::TaskId, PrKey)>> {
        let in_scope = self.db.scope();
        // `task_prs.repo` is the lowercased `owner/name` (`project::row_repo`).
        let rows = sqlx::query(
            r"SELECT DISTINCT p.task_id, m.forge, m.host, m.repo_path, m.number
                FROM engine_marks m
                JOIN task_prs p
                  ON p.scope_id = ?1 AND p.repo = lower(m.repo_path)
                 AND p.number = m.number
               WHERE m.scope_id = ?1
                 AND m.rule LIKE 'pr\_followup:%' ESCAPE '\'
                 AND m.head_sha LIKE 'round:%' AND m.head_sha NOT LIKE '%:create%'
                 AND COALESCE(json_type(m.detail, '$.closed'), '') <> 'true'
                 AND p.state IN ('merged', 'closed')
               ORDER BY m.repo_path, m.number",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| Ok((uuid_of(&r.try_get::<String, _>("task_id")?)?, key_from(r)?)))
            .collect()
    }

    pub(super) async fn upsert_shadow_diff(
        &self,
        d: &ShadowDiffWrite<'_>,
    ) -> StoreResult<ShadowDiff> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert: the `CASE`s are the rule. The same comparison only counts; a changed
        // one replaces the row's verdict and reasons and starts counting again.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_shadow_diffs
                 (scope_id, id, forge, host, repo_path, number, head_sha, rule, task_id,
                  verdict, engine_decision, engine_reason, old_reason, engine_action_id,
                  first_seen_at, last_seen_at, seen_count, engine_kind, old_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, 1, ?16,
                     ?17)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO UPDATE SET
                 seen_count = CASE
                     WHEN engine_shadow_diffs.verdict = excluded.verdict
                      AND engine_shadow_diffs.engine_reason = excluded.engine_reason
                      AND engine_shadow_diffs.old_reason = excluded.old_reason
                      AND engine_shadow_diffs.engine_kind IS excluded.engine_kind
                      AND engine_shadow_diffs.old_kind IS excluded.old_kind
                     THEN engine_shadow_diffs.seen_count + 1 ELSE 1 END,
                 verdict = excluded.verdict,
                 engine_decision = excluded.engine_decision,
                 engine_reason = excluded.engine_reason,
                 old_reason = excluded.old_reason,
                 engine_kind = excluded.engine_kind,
                 old_kind = excluded.old_kind,
                 engine_action_id = excluded.engine_action_id,
                 task_id = COALESCE(excluded.task_id, engine_shadow_diffs.task_id),
                 last_seen_at = excluded.last_seen_at
             RETURNING ",
            diff_cols!()
        ))
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(&d.key.forge)
        .bind(&d.key.host)
        .bind(&d.key.repo_path)
        .bind(d.key.number)
        .bind(d.head_sha)
        .bind(d.rule)
        .bind(d.task_id.map(|t| t.to_string()))
        .bind(d.verdict.as_str())
        .bind(d.engine_decision.as_str())
        .bind(d.engine_reason)
        .bind(d.old_reason)
        .bind(d.engine_action_id.map(|t| t.to_string()))
        .bind(ts::enc(d.now))
        .bind(d.engine_kind)
        .bind(d.old_kind)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        diff_from(&row)
    }

    pub(super) async fn list_shadow_diffs(
        &self,
        f: &ShadowDiffFilter,
    ) -> StoreResult<Vec<ShadowDiff>> {
        let in_scope = self.db.scope();
        // The decision row's first sighting is when the engine decided; it is read here,
        // not stored on the diff, so a pruned row leaves it unknown.
        let rows = sqlx::query(concat!(
            "SELECT ",
            diff_cols!(),
            ", (SELECT a.first_seen_at FROM engine_actions a
                 WHERE a.scope_id = ?1
                   AND a.id = engine_shadow_diffs.engine_action_id) AS decided_at
               FROM engine_shadow_diffs
              WHERE scope_id = ?1 AND (?2 IS NULL OR verdict = ?2)
                AND (?3 IS NULL OR repo_path = ?3)
                AND (?4 IS NULL OR rule = ?4 OR substr(rule, 1, length(?4) + 1) = ?4 || ':')
                AND (?6 IS NULL OR first_seen_at < ?6 OR (first_seen_at = ?6 AND id < ?7))
              ORDER BY CASE WHEN ?8 THEN first_seen_at END DESC, CASE WHEN ?8 THEN id END DESC,
                       last_seen_at DESC, id DESC
              LIMIT ?5"
        ))
        .bind(in_scope)
        .bind(f.verdict.map(|v| v.as_str()))
        .bind(f.repo_path.as_deref())
        .bind(f.rule.as_deref())
        .bind(f.row_limit())
        .bind(f.before.map(|(t, _)| ts::enc(t)))
        .bind(f.before.map(|(_, id)| id.to_string()))
        .bind(f.by_first_seen)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let mut d = diff_from(r)?;
                d.decided_at = r
                    .try_get::<Option<String>, _>("decided_at")?
                    .map(|t| ts::dec(&t))
                    .transpose()?;
                Ok(d)
            })
            .collect()
    }
}

/// The insert of one observe-log row; a second insert of the same id does nothing.
fn observation_insert<'q>(
    in_scope: &'q str,
    o: &'q NewEngineObservation<'q>,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    sqlx::query(
        "INSERT INTO engine_observations
             (scope_id, id, forge, host, repo_path, number, reason, attempt, started_at,
              finished_at, duration_ms, outcome, error_class, error, prs_read, written,
              truncated, origin, origin_detail, reads)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(in_scope)
    .bind(o.id.to_string())
    .bind(&o.key.forge)
    .bind(&o.key.host)
    .bind(&o.key.repo_path)
    .bind(o.key.number)
    .bind(o.reason.as_str())
    .bind(o.attempt)
    .bind(ts::enc(o.started_at))
    .bind(ts::enc(o.finished_at))
    .bind(o.duration_ms.max(0))
    .bind(o.outcome.as_str())
    .bind(o.error_class)
    .bind(o.error.map(cut_observation_error))
    .bind(o.prs_read)
    .bind(o.written)
    .bind(i64::from(o.truncated))
    .bind(o.source.origin.as_str())
    .bind(o.source.detail.as_deref())
    .bind(o.source.reads_text())
}

macro_rules! observation_cols {
    () => {
        "id, forge, host, repo_path, number, reason, attempt, started_at, finished_at, \
         duration_ms, outcome, error_class, error, prs_read, written, truncated, origin, \
         origin_detail, reads"
    };
}

fn observation_from(r: &SqliteRow) -> StoreResult<EngineObservation> {
    Ok(EngineObservation {
        id: uuid_of(r.try_get("id")?)?,
        key: key_from(r)?,
        reason: parse_text(r.try_get("reason")?)?,
        attempt: r.try_get("attempt")?,
        started_at: ts::dec(r.try_get("started_at")?)?,
        finished_at: ts::dec(r.try_get("finished_at")?)?,
        duration_ms: r.try_get("duration_ms")?,
        outcome: parse_text(r.try_get("outcome")?)?,
        error_class: r.try_get("error_class")?,
        error: r.try_get("error")?,
        prs_read: r.try_get("prs_read")?,
        written: r.try_get("written")?,
        truncated: r.try_get::<i64, _>("truncated")? != 0,
        source: source_from(r)?,
    })
}

impl SqliteStore {
    pub(super) async fn record_engine_observation(
        &self,
        o: &NewEngineObservation<'_>,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        observation_insert(in_scope, o).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn record_engine_pass(
        &self,
        pass: &crate::store::EnginePass,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at, host, role)
             VALUES (?1, ?2, 1, NULL, ?3, ?4, ?5)
             ON CONFLICT (scope_id, domain) DO UPDATE SET rebuilt_at = excluded.rebuilt_at,
                 host = excluded.host, role = excluded.role",
        )
        .bind(self.db.scope())
        .bind(crate::store::ENGINE_PASS)
        .bind(ts::enc(pass.at))
        .bind(&pass.host)
        .bind(&pass.role)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn last_engine_pass(&self) -> StoreResult<Option<crate::store::EnginePass>> {
        let row = sqlx::query(
            "SELECT rebuilt_at, host, role FROM rollup_state WHERE scope_id = ?1 AND domain = ?2",
        )
        .bind(self.db.scope())
        .bind(crate::store::ENGINE_PASS)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(crate::store::EnginePass {
                at: ts::dec(r.try_get("rebuilt_at")?)?,
                host: r.try_get::<Option<String>, _>("host")?.unwrap_or_default(),
                role: r.try_get::<Option<String>, _>("role")?.unwrap_or_default(),
            })
        })
        .transpose()
    }

    pub(super) async fn latest_engine_observations(&self) -> StoreResult<Vec<EngineObservation>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            observation_cols!(),
            // Each repo's newest row through `engine_observations_repo`, one probe per repo,
            // instead of numbering every row the retention keeps.
            " FROM (SELECT o.* FROM (SELECT DISTINCT forge, host, repo_path
                                        FROM engine_observations
                                       WHERE scope_id = ?1 AND number = 0) k
                      JOIN engine_observations o ON o.scope_id = ?1 AND o.id = (
                           SELECT i.id FROM engine_observations i
                            WHERE i.scope_id = ?1 AND i.forge = k.forge AND i.host = k.host
                              AND i.repo_path = k.repo_path AND i.number = 0
                            ORDER BY i.finished_at DESC, i.id DESC LIMIT 1))
              ORDER BY repo_path, host, forge"
        ))
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(observation_from).collect()
    }

    pub(super) async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<ObservationTally>> {
        let in_scope = self.db.scope();
        let rows: Vec<(String, Option<String>, Option<String>, i64)> = sqlx::query_as(
            "SELECT outcome, error_class, origin, COUNT(*) AS n FROM engine_observations
              WHERE scope_id = ?1 AND finished_at >= ?2
              GROUP BY outcome, error_class, origin
              ORDER BY n DESC, outcome, COALESCE(error_class, ''), COALESCE(origin, '')",
        )
        .bind(in_scope)
        .bind(ts::enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.into_iter()
            .map(|(outcome, error_class, origin, count)| {
                Ok(ObservationTally {
                    outcome: parse_text(&outcome)?,
                    error_class,
                    origin: origin.as_deref().map(parse_text).transpose()?,
                    count,
                })
            })
            .collect()
    }

    pub(super) async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<EngineWork>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            work_cols!(),
            " FROM engine_work WHERE scope_id = ?1
              ORDER BY CASE WHEN state = 'leased' THEN 0 ELSE 1 END, priority DESC, not_before,
                       repo_path, number, id
              LIMIT ?2"
        ))
        .bind(in_scope)
        .bind(i64::from(limit.min(ENGINE_WORK_LIST_MAX)))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(work_from).collect()
    }

    pub(super) async fn engine_snapshot_counts(&self) -> StoreResult<Vec<RepoSnapshotCount>> {
        let in_scope = self.db.scope();
        let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT forge, host, repo_path, COUNT(*),
                    SUM(CASE WHEN state = 'open' THEN 1 ELSE 0 END)
               FROM pr_snapshots WHERE scope_id = ?1
              GROUP BY forge, host, repo_path
              ORDER BY repo_path, host, forge",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(forge, host, repo_path, total, open)| RepoSnapshotCount {
                forge,
                host,
                repo_path,
                total,
                open,
            })
            .collect())
    }
}
