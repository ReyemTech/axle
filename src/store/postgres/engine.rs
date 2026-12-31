//! The delivery engine's work queue (see `store::engine`).

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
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

use super::PostgresStore;
use super::common::{begin, parse_text, scope_lock};

/// Serializes `mark_pr_gone` with `clear_found_prs` within a scope.
const PR_GONE_LOCK: i32 = 0x6178_6c67; // "axlg"
/// Serializes `put_engine_mark_capped`'s count and insert within a PR.
const ROUND_CAP_LOCK: i32 = 0x6178_6c62; // "axlb"

macro_rules! work_cols {
    () => {
        "id, forge, host, repo_path, number, reason, priority, origin, origin_detail, state, \
         not_before, lease_token, lease_until, attempts, requeue, last_error, last_error_class, \
         created_at, updated_at"
    };
}

/// The `origin`, `origin_detail` and `reads` columns of an observation or action row.
fn source_from(r: &PgRow) -> StoreResult<Option<Source>> {
    Source::from_columns(
        r.try_get("origin")?,
        r.try_get("origin_detail")?,
        r.try_get("reads")?,
    )
    .map_err(StoreError::Corrupt)
}

fn work_from(r: &PgRow) -> StoreResult<EngineWork> {
    Ok(EngineWork {
        id: r.try_get("id")?,
        key: PrKey {
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo_path: r.try_get("repo_path")?,
            number: r.try_get("number")?,
        },
        reason: parse_text(r.try_get("reason")?)?,
        priority: i64::from(r.try_get::<i32, _>("priority")?),
        origin: parse_text(r.try_get("origin")?)?,
        origin_detail: r.try_get("origin_detail")?,
        state: parse_text(r.try_get("state")?)?,
        not_before: r.try_get("not_before")?,
        lease_token: r.try_get("lease_token")?,
        lease_until: r.try_get("lease_until")?,
        attempts: i64::from(r.try_get::<i32, _>("attempts")?),
        requeue: r.try_get("requeue")?,
        last_error: r.try_get("last_error")?,
        last_error_class: r.try_get("last_error_class")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

/// Inserts the snapshot row of `s.key` only when there is none; whether it wrote.
async fn insert_snapshot(c: &mut PgConnection, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
    let n = sqlx::query(
        "INSERT INTO pr_snapshots
             (forge, host, repo_path, number, head_sha, base_sha, state, draft, ci,
              merge_state, patch_hash, snapshot, credential, taken_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (scope_id, forge, host, repo_path, number) DO NOTHING",
    )
    .bind(&s.key.forge)
    .bind(&s.key.host)
    .bind(&s.key.repo_path)
    .bind(s.key.number)
    .bind(s.head_sha)
    .bind(s.base_sha)
    .bind(s.state)
    .bind(s.draft)
    .bind(s.ci)
    .bind(s.merge_state)
    .bind(s.patch_hash)
    .bind(s.snapshot)
    .bind(s.credential)
    .bind(s.taken_at)
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// Replaces the snapshot row of `s.key` while its `revision` is `expected_revision`;
/// whether it wrote.
async fn replace_snapshot(
    c: &mut PgConnection,
    s: &SnapshotWrite<'_>,
    expected_revision: i64,
) -> StoreResult<bool> {
    // One statement: the `revision` in the `WHERE` is the rule, so of two writers that
    // read the same revision exactly one wins (the loser re-checks it after the winner's
    // row lock is released, and no longer matches).
    let n = sqlx::query(
        "UPDATE pr_snapshots
            SET head_sha = $5, base_sha = $6, state = $7, draft = $8, ci = $9,
                merge_state = $10, patch_hash = $11, snapshot = $12, credential = $13,
                taken_at = $14, revision = revision + 1
          WHERE forge = $1 AND host = $2 AND repo_path = $3 AND number = $4
            AND revision = $15",
    )
    .bind(&s.key.forge)
    .bind(&s.key.host)
    .bind(&s.key.repo_path)
    .bind(s.key.number)
    .bind(s.head_sha)
    .bind(s.base_sha)
    .bind(s.state)
    .bind(s.draft)
    .bind(s.ci)
    .bind(s.merge_state)
    .bind(s.patch_hash)
    .bind(s.snapshot)
    .bind(s.credential)
    .bind(s.taken_at)
    .bind(expected_revision)
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(n == 1)
}

impl PostgresStore {
    pub(super) async fn enqueue_engine_work(
        &self,
        w: &NewEngineWork<'_>,
    ) -> StoreResult<EngineWork> {
        let mut tx = begin(&self.db).await?;
        // One upsert: the `CASE`s are the dedupe rules. A queued row keeps its backoff unless
        // a nudge lowers it; a leased row records that it must run again, at the time the first
        // request since the claim asked for (a later nudge lowers it). A queued row
        // keeps the highest priority (and its origin) asked for. A leased row keeps the
        // running attempt's (a lease that runs out is claimed again at it) and gathers the
        // highest asked for since the claim in `next_*`, which the finish applies.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_work
                 (id, forge, host, repo_path, number, reason, priority, origin, origin_detail,
                  state, not_before, attempts, requeue, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $9, $10, $11, 'queued', $7, 0, false, $8, $8)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 priority = CASE WHEN engine_work.state = 'leased' THEN engine_work.priority
                                 ELSE GREATEST(engine_work.priority, excluded.priority) END,
                 origin = CASE WHEN engine_work.state = 'queued'
                                    AND excluded.priority >= engine_work.priority
                               THEN excluded.origin ELSE engine_work.origin END,
                 origin_detail = CASE WHEN engine_work.state = 'queued'
                                           AND excluded.priority >= engine_work.priority
                                      THEN excluded.origin_detail
                                      ELSE engine_work.origin_detail END,
                 next_priority = CASE WHEN engine_work.state = 'leased'
                                      THEN GREATEST(COALESCE(engine_work.next_priority, -1),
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
                                   THEN LEAST(engine_work.not_before, excluded.not_before)
                                   ELSE engine_work.not_before END,
                 requeue = CASE WHEN engine_work.state = 'leased' THEN true
                                ELSE engine_work.requeue END,
                 updated_at = CASE WHEN engine_work.state = 'leased' OR excluded.reason = 'nudge'
                                   THEN excluded.updated_at ELSE engine_work.updated_at END
             RETURNING ",
            work_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.reason.as_str())
        .bind(w.not_before)
        .bind(w.now)
        .bind(int4(w.origin.priority()))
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
        let mut tx = begin(&self.db).await?;
        // One guarded statement: the subquery locks the due row with the highest priority,
        // then the smallest `not_before`, skipping rows another worker holds, and the outer
        // `WHERE` re-checks it on the row it updates.
        let row = sqlx::query(concat!(
            "UPDATE engine_work
                SET state = 'leased', lease_token = $1, lease_until = $2, updated_at = $3
              WHERE ((state = 'queued' AND not_before <= $3)
                     OR (state = 'leased' AND lease_until < $3))
                AND id = (
                    SELECT e.id FROM engine_work e
                     WHERE ((e.state = 'queued' AND e.not_before <= $3)
                            OR (e.state = 'leased' AND e.lease_until < $3))
                     ORDER BY e.priority DESC, e.not_before, e.id
                     LIMIT 1
                     FOR UPDATE SKIP LOCKED)
             RETURNING ",
            work_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(now + lease_for)
        .bind(now)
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
        let mut tx = begin(&self.db).await?;
        let n = match end {
            WorkEnd::Done => {
                // Lock the row first, so a concurrent enqueue cannot set `requeue` between
                // the check and the change.
                let requeue: Option<bool> = sqlx::query_scalar(
                    "SELECT requeue FROM engine_work
                      WHERE id = $1 AND state = 'leased' AND lease_token = $2
                        FOR UPDATE",
                )
                .bind(id)
                .bind(lease_token)
                .fetch_optional(&mut *tx)
                .await?;
                match requeue {
                    None => 0,
                    Some(true) => sqlx::query(
                        "UPDATE engine_work
                            SET state = 'queued', requeue = false, attempts = 0,
                                last_error = NULL, last_error_class = NULL,
                                lease_token = NULL, lease_until = NULL, updated_at = $3,
                                priority = COALESCE(next_priority, priority),
                                origin = COALESCE(next_origin, origin),
                                origin_detail = CASE WHEN next_origin IS NULL
                                                     THEN origin_detail
                                                     ELSE next_origin_detail END,
                                next_priority = NULL, next_origin = NULL,
                                next_origin_detail = NULL
                          WHERE id = $1 AND state = 'leased' AND lease_token = $2",
                    )
                    .bind(id)
                    .bind(lease_token)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected(),
                    Some(false) => sqlx::query(
                        "DELETE FROM engine_work
                          WHERE id = $1 AND state = 'leased' AND lease_token = $2",
                    )
                    .bind(id)
                    .bind(lease_token)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected(),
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
                    SET state = 'queued', requeue = false, attempts = attempts + 1,
                        not_before = CASE WHEN COALESCE(next_priority, -1) > priority
                                          THEN LEAST(not_before, $3) ELSE $3 END,
                        last_error_class = $4, last_error = $5,
                        lease_token = NULL, lease_until = NULL, updated_at = $6,
                        priority = GREATEST(priority, COALESCE(next_priority, -1)),
                        origin = CASE WHEN COALESCE(next_priority, -1) > priority
                                      THEN next_origin ELSE origin END,
                        origin_detail = CASE WHEN COALESCE(next_priority, -1) > priority
                                             THEN next_origin_detail ELSE origin_detail END,
                        next_priority = NULL, next_origin = NULL, next_origin_detail = NULL
                  WHERE id = $1 AND state = 'leased' AND lease_token = $2",
            )
            .bind(id)
            .bind(lease_token)
            .bind(not_before)
            .bind(error_class)
            .bind(error)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
        };
        if n == 1
            && let Some(o) = log
        {
            observation_insert(o).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>> {
        sqlx::query(concat!(
            "SELECT ",
            work_cols!(),
            " FROM engine_work
              WHERE forge = $1 AND host = $2 AND repo_path = $3 AND number = $4"
        ))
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
        let due: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT MIN(CASE WHEN state = 'queued' THEN not_before ELSE lease_until END)
               FROM engine_work",
        )
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(due)
    }
}

macro_rules! snapshot_cols {
    () => {
        "forge, host, repo_path, number, head_sha, base_sha, state, draft, ci, merge_state, \
         patch_hash, snapshot, credential, taken_at, revision"
    };
}

fn snapshot_from(r: &PgRow) -> StoreResult<StoredSnapshot> {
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
        draft: r.try_get("draft")?,
        ci: r.try_get("ci")?,
        merge_state: r.try_get("merge_state")?,
        patch_hash: r.try_get("patch_hash")?,
        snapshot: r.try_get("snapshot")?,
        credential: r.try_get("credential")?,
        taken_at: r.try_get("taken_at")?,
        revision: r.try_get("revision")?,
    })
}

impl PostgresStore {
    pub(super) async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // One statement: the `WHERE` on the conflict branch is the rule, so an older
        // observation never replaces a newer one. Every write bumps `revision`, so a patch
        // read before it fails its compare-and-swap (`replace_pr_snapshot`).
        let n = sqlx::query(
            "INSERT INTO pr_snapshots
                 (forge, host, repo_path, number, head_sha, base_sha, state, draft, ci,
                  merge_state, patch_hash, snapshot, credential, taken_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 head_sha = excluded.head_sha, base_sha = excluded.base_sha,
                 state = excluded.state, draft = excluded.draft, ci = excluded.ci,
                 merge_state = excluded.merge_state, patch_hash = excluded.patch_hash,
                 snapshot = excluded.snapshot, credential = excluded.credential,
                 taken_at = excluded.taken_at, revision = pr_snapshots.revision + 1
             WHERE excluded.taken_at >= pr_snapshots.taken_at",
        )
        .bind(&s.key.forge)
        .bind(&s.key.host)
        .bind(&s.key.repo_path)
        .bind(s.key.number)
        .bind(s.head_sha)
        .bind(s.base_sha)
        .bind(s.state)
        .bind(s.draft)
        .bind(s.ci)
        .bind(s.merge_state)
        .bind(s.patch_hash)
        .bind(s.snapshot)
        .bind(s.credential)
        .bind(s.taken_at)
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
        let mut tx = begin(&self.db).await?;
        if merge.is_some() {
            // Before the row lock, in the order `record_delivery_merge` takes it.
            scope_lock(&mut tx, super::delivery_merges::DELIVERY_MERGES_LOCK).await?;
        }
        let wrote = match expected_revision {
            None => insert_snapshot(&mut tx, s).await?,
            Some(rev) => replace_snapshot(&mut tx, s, rev).await?,
        };
        if !wrote {
            // A lost write records nothing: the winner records its own merge.
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(w) = merge {
            super::delivery_merges::record_merge(&mut tx, w).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>> {
        sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE forge = $1 AND host = $2 AND repo_path = $3 AND number = $4"
        ))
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
        let forges: Vec<&str> = keys.iter().map(|k| k.forge.as_str()).collect();
        let hosts: Vec<&str> = keys.iter().map(|k| k.host.as_str()).collect();
        let repos: Vec<&str> = keys.iter().map(|k| k.repo_path.as_str()).collect();
        let numbers: Vec<i64> = keys.iter().map(|k| k.number).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE (forge, host, repo_path, number) IN (
                    SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::bigint[]))
              ORDER BY forge, host, repo_path, number"
        ))
        .bind(forges)
        .bind(hosts)
        .bind(repos)
        .bind(numbers)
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
        let rows = sqlx::query(concat!(
            "SELECT ",
            snapshot_cols!(),
            " FROM pr_snapshots
              WHERE forge = $1 AND host = $2 AND repo_path = $3
              ORDER BY number"
        ))
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(snapshot_from).collect()
    }

    pub(super) async fn mark_pr_gone(&self, key: &PrKey, at: OffsetDateTime) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        // Serialized with `clear_found_prs`: a snapshot committed while this mark checks for
        // one is then either seen here or swept after this commits.
        scope_lock(&mut tx, PR_GONE_LOCK).await?;
        sqlx::query(
            "INSERT INTO pr_gone (forge, host, repo_path, number, gone_at)
             SELECT $1, $2, $3, $4, $5
              WHERE NOT EXISTS (
                  SELECT 1 FROM pr_snapshots s
                   WHERE s.forge = $1 AND s.host = $2 AND s.repo_path = $3
                     AND s.number = $4
                     AND COALESCE((s.snapshot ->> 'read_started_at')::timestamptz, s.taken_at)
                         >= $5)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 gone_at = excluded.gone_at
             WHERE excluded.gone_at > pr_gone.gone_at",
        )
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .bind(at)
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
        let mut tx = begin(&self.db).await?;
        scope_lock(&mut tx, PR_GONE_LOCK).await?;
        let n = sqlx::query(
            "DELETE FROM pr_gone g
              WHERE g.forge = $1 AND g.host = $2 AND g.repo_path = $3
                AND EXISTS (
                    SELECT 1 FROM pr_snapshots s
                     WHERE s.scope_id = g.scope_id AND s.forge = g.forge AND s.host = g.host
                       AND s.repo_path = g.repo_path AND s.number = g.number
                       AND COALESCE((s.snapshot ->> 'read_started_at')::timestamptz, s.taken_at)
                           >= g.gone_at)",
        )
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
        let rows = sqlx::query(
            "SELECT number, gone_at FROM pr_gone
              WHERE forge = $1 AND host = $2 AND repo_path = $3
              ORDER BY number",
        )
        .bind(forge)
        .bind(host)
        .bind(repo_path)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("number")?, r.try_get("gone_at")?)))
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
        // Each expression is its index's (`pr_snapshots_open_head`, `pr_snapshots_open_base`),
        // word for word.
        macro_rules! by {
            ($field:literal, $same:literal) => {
                concat!(
                    "SELECT ",
                    snapshot_cols!(),
                    " FROM pr_snapshots
                      WHERE forge = $1 AND host = $2 AND repo_path = $3
                        AND (snapshot -> 'change' ->> '",
                    $field,
                    "') = $4
                        AND state = 'open'",
                    $same,
                    "
                        AND taken_at >= COALESCE((
                            SELECT o.started_at FROM engine_observations o
                             WHERE o.forge = $1 AND o.host = $2 AND o.repo_path = $3
                               AND o.number = 0 AND o.outcome = 'ok' AND NOT o.truncated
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
                "source_branch",
                " AND (snapshot -> 'change' ->> 'cross_repository') = 'false'"
            ),
            BranchSide::Base => by!("target_branch", ""),
        };
        let rows = sqlx::query(sql)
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
        let batch = i64::from(batch.max(1));
        let mut tx = begin(&self.db).await?;
        let actions = sqlx::query(
            "DELETE FROM engine_actions WHERE ctid IN (
                 SELECT ctid FROM engine_actions
                  WHERE scope_id = axl_current_scope() AND last_seen_at < $1
                    AND NOT EXISTS (
                        SELECT 1 FROM engine_sends e
                         WHERE e.scope_id = axl_current_scope()
                           AND e.scope_id = engine_actions.scope_id
                           AND e.send_key = engine_actions.idempotency_key
                           AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                           AND e.state IN ('sending', 'failed'))
                  LIMIT $2)",
        )
        .bind(before)
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let snapshots = sqlx::query(
            "DELETE FROM pr_snapshots AS target WHERE target.ctid IN (
                 SELECT snap.ctid FROM pr_snapshots snap
                  WHERE snap.scope_id = axl_current_scope() AND snap.taken_at < $1
                    AND NOT (snap.state = 'merged' AND EXISTS (
                        SELECT 1 FROM task_prs p
                        JOIN tasks t ON t.id = p.task_id AND t.scope_id = axl_current_scope()
                          AND t.scope_id = p.scope_id
                        JOIN project_delivery d
                          ON d.project_id = t.project_id AND d.scope_id = axl_current_scope()
                          AND d.scope_id = t.scope_id
                        WHERE p.scope_id = snap.scope_id AND p.number = snap.number
                          AND lower(p.repo) = lower(snap.repo_path)
                          AND t.status <> 'cancelled'
                          AND ((t.status <> 'done' OR t.updated_at >= $1) OR EXISTS (
                              SELECT 1 FROM engine_sends e
                               WHERE e.scope_id = axl_current_scope()
                                 AND e.scope_id = snap.scope_id AND e.task_id = t.id
                                 AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                                 AND e.state IN ('sending', 'failed')))
                          AND d.github_enabled AND d.repo IS NOT NULL
                          AND lower(d.repo) = lower(p.repo) AND d.stages <> '[]'::jsonb
                          AND (
                              COALESCE(CASE t.delivery_stage
                                  WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                  WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END, 0)
                                < CASE (
                                    SELECT stage.value FROM jsonb_array_elements_text(d.stages)
                                      WITH ORDINALITY AS stage(value, ord)
                                     ORDER BY stage.ord DESC LIMIT 1)
                                  WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                  WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END
                              OR EXISTS (
                                  SELECT 1 FROM engine_sends e
                                   WHERE e.scope_id = axl_current_scope()
                                     AND e.scope_id = snap.scope_id AND e.task_id = t.id
                                     AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                                     AND e.state IN ('sending', 'failed'))
                              OR EXISTS (
                                  SELECT 1 FROM engine_marks am
                                   WHERE am.scope_id = axl_current_scope()
                                     AND am.scope_id = snap.scope_id
                                     AND lower(am.repo_path) = lower(p.repo)
                                     AND am.number = p.number
                                     AND lower(am.head_sha) = lower(snap.head_sha)
                                     AND am.rule = 'auto_merge_request'
                                     AND am.detail->>'audited' IS DISTINCT FROM 'true')
                          )
                    ))
                    AND NOT EXISTS (
                        SELECT 1 FROM engine_marks m
                        JOIN engine_marks o ON o.scope_id = axl_current_scope()
                          AND o.scope_id = m.scope_id
                          AND o.forge = m.forge AND o.host = m.host
                          AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                          AND o.head_sha = 'stack_order'
                        JOIN tasks ot ON ot.scope_id = axl_current_scope()
                          AND ot.scope_id = o.scope_id
                          AND ot.id = (o.detail->>'task')::uuid
                         WHERE m.scope_id = axl_current_scope()
                           AND m.scope_id = snap.scope_id AND m.number = snap.number
                           AND lower(m.repo_path) = lower(snap.repo_path)
                           AND m.head_sha IN ('stack_order', 'stack_order_member')
                           AND m.rule LIKE 'stack_order:%'
                           AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                             OR (m.head_sha = 'stack_order_member'
                                 AND o.number::text = m.detail->>'parent'))
                           AND o.detail->>'closed' IS DISTINCT FROM 'true'
                           AND (ot.status NOT IN ('done', 'cancelled')
                             OR o.detail->>'closing' = 'true'))
                  LIMIT $2)",
        )
        .bind(before)
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let shadow_diffs = sqlx::query(
            "DELETE FROM engine_shadow_diffs WHERE ctid IN (
                 SELECT ctid FROM engine_shadow_diffs
                  WHERE scope_id = axl_current_scope() AND last_seen_at < $1 LIMIT $2)",
        )
        .bind(before)
        .bind(batch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let observations = sqlx::query(
            "DELETE FROM engine_observations WHERE ctid IN (
                 SELECT ctid FROM engine_observations
                  WHERE scope_id = axl_current_scope() AND finished_at < $1 LIMIT $2)",
        )
        .bind(before)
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

fn key_from(r: &PgRow) -> StoreResult<PrKey> {
    Ok(PrKey {
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        repo_path: r.try_get("repo_path")?,
        number: r.try_get("number")?,
    })
}

fn action_from(r: &PgRow) -> StoreResult<EngineAction> {
    Ok(EngineAction {
        id: r.try_get("id")?,
        key: key_from(r)?,
        head_sha: r.try_get("head_sha")?,
        rule: r.try_get("rule")?,
        task_id: r.try_get("task_id")?,
        decision: parse_text(r.try_get("decision")?)?,
        action_kind: r.try_get("action_kind")?,
        idempotency_key: r.try_get("idempotency_key")?,
        reason: r.try_get("reason")?,
        mode: parse_text(r.try_get("mode")?)?,
        outcome: parse_text(r.try_get("outcome")?)?,
        error_class: r.try_get("error_class")?,
        credential: r.try_get("credential")?,
        detail: r.try_get("detail")?,
        first_seen_at: r.try_get("first_seen_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
        seen_count: i64::from(r.try_get::<i32, _>("seen_count")?),
        finished_at: r.try_get("finished_at")?,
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

fn diff_from(r: &PgRow) -> StoreResult<ShadowDiff> {
    Ok(ShadowDiff {
        id: r.try_get("id")?,
        key: key_from(r)?,
        head_sha: r.try_get("head_sha")?,
        rule: r.try_get("rule")?,
        task_id: r.try_get("task_id")?,
        verdict: parse_text(r.try_get("verdict")?)?,
        engine_decision: parse_text(r.try_get("engine_decision")?)?,
        engine_reason: r.try_get("engine_reason")?,
        old_reason: r.try_get("old_reason")?,
        engine_kind: r.try_get("engine_kind")?,
        old_kind: r.try_get("old_kind")?,
        engine_action_id: r.try_get("engine_action_id")?,
        decided_at: None,
        first_seen_at: r.try_get("first_seen_at")?,
        last_seen_at: r.try_get("last_seen_at")?,
        seen_count: i64::from(r.try_get::<i32, _>("seen_count")?),
    })
}

impl PostgresStore {
    pub(super) async fn record_engine_action(
        &self,
        w: &EngineActionWrite<'_>,
    ) -> StoreResult<EngineAction> {
        let mut tx = begin(&self.db).await?;
        // One writer per (PR, head, rule) at a time, so the newest-row check and the change
        // see one state.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!(
                "engine_actions/{}/{}/{}/{}/{}/{}",
                w.key.forge, w.key.host, w.key.repo_path, w.key.number, w.head_sha, w.rule
            ))
            .execute(&mut *tx)
            .await?;
        let bumped = sqlx::query(concat!(
            "UPDATE engine_actions
                SET last_seen_at = $13, seen_count = seen_count + 1,
                    origin = COALESCE($17::text, origin),
                    origin_detail = CASE WHEN $17::text IS NULL THEN origin_detail
                                         ELSE $18::text END,
                    reads = CASE WHEN $17::text IS NULL THEN reads ELSE $19::text END
              WHERE id = (
                    SELECT e.id FROM engine_actions e
                     WHERE e.forge = $1 AND e.host = $2 AND e.repo_path = $3
                       AND e.number = $4 AND e.head_sha = $5 AND e.rule = $6
                       AND e.task_id IS NOT DISTINCT FROM $16
                     ORDER BY e.first_seen_at DESC, e.id DESC LIMIT 1)
                AND decision = $7 AND action_kind IS NOT DISTINCT FROM $8
                AND idempotency_key IS NOT DISTINCT FROM $9 AND reason = $10 AND mode = $11
                AND outcome = $12 AND error_class IS NOT DISTINCT FROM $14
                AND credential IS NOT DISTINCT FROM $15
             RETURNING ",
            action_cols!()
        ))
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
        .bind(w.now)
        .bind(w.error_class)
        .bind(w.credential)
        .bind(w.task_id)
        .bind(w.source.map(|s| s.origin.as_str()))
        .bind(w.source.and_then(|s| s.detail.as_deref()))
        .bind(w.source.map(Source::reads_text))
        .fetch_optional(&mut *tx)
        .await?;
        let row = match bumped {
            Some(row) => row,
            None => {
                let finished = (w.outcome != ActionOutcome::Pending).then_some(w.now);
                sqlx::query(concat!(
                    "INSERT INTO engine_actions
                         (id, forge, host, repo_path, number, head_sha, rule, task_id,
                          decision, action_kind, idempotency_key, reason, mode, outcome,
                          error_class, credential, detail, first_seen_at, last_seen_at,
                          seen_count, finished_at, origin, origin_detail, reads)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                             $15, $16, $17, $18, $18, 1, $19, $20, $21, $22)
                     RETURNING ",
                    action_cols!()
                ))
                .bind(Uuid::now_v7())
                .bind(&w.key.forge)
                .bind(&w.key.host)
                .bind(&w.key.repo_path)
                .bind(w.key.number)
                .bind(w.head_sha)
                .bind(w.rule)
                .bind(w.task_id)
                .bind(w.decision.as_str())
                .bind(w.action_kind)
                .bind(w.idempotency_key)
                .bind(w.reason)
                .bind(w.mode.as_str())
                .bind(w.outcome.as_str())
                .bind(w.error_class)
                .bind(w.credential)
                .bind(w.detail)
                .bind(w.now)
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
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM engine_actions
                             WHERE idempotency_key = $1 AND outcome = 'done')",
        )
        .bind(idempotency_key)
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(found)
    }

    pub(super) async fn list_engine_actions(
        &self,
        f: &EngineActionFilter,
    ) -> StoreResult<Vec<EngineAction>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            action_cols!(),
            " FROM engine_actions
              WHERE ($1::text IS NULL OR repo_path = $1) AND ($2::bigint IS NULL OR number = $2)
                AND ($3::text IS NULL OR head_sha = $3) AND ($4::text IS NULL OR rule = $4)
                AND ($5::text IS NULL OR outcome = $5) AND ($6::text IS NULL OR credential = $6)
                AND ($7::uuid IS NULL OR task_id = $7)
                AND ($10::text IS NULL OR origin = $10
                     OR (',' || COALESCE(reads, '') || ',') LIKE ('%,' || $10 || ',%'))
                AND ($8::boolean OR NOT (decision = 'skip' AND
                     (reason LIKE 'PR is merged%' OR reason LIKE 'PR is closed%' OR
                      reason LIKE 'PR was closed without merging%')))
                AND ($11::text IS NULL OR idempotency_key = $11)
                AND ($12::timestamptz IS NULL OR (first_seen_at, id) < ($12, $13::uuid))
              ORDER BY first_seen_at DESC, id DESC
              LIMIT $9"
        ))
        .bind(f.repo_path.as_deref())
        .bind(f.number)
        .bind(f.head_sha.as_deref())
        .bind(f.rule.as_deref())
        .bind(f.outcome.map(ActionOutcome::as_str))
        .bind(f.credential.as_deref())
        .bind(f.task_id)
        .bind(f.include_terminal_skips)
        .bind(f.row_limit())
        .bind(f.source.as_deref())
        .bind(f.idempotency_key.as_deref())
        .bind(f.before.map(|(t, _)| t))
        .bind(f.before.map(|(_, id)| id))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(action_from).collect()
    }

    pub(super) async fn engine_dequeue_removal_counts_since(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<crate::store::EngineDequeueReasonCount>> {
        let rows = sqlx::query_as::<_, (Option<String>, i64)>(
            "WITH ranked_removals AS (
                 SELECT CASE WHEN jsonb_typeof(detail->'reason') = 'string'
                             THEN detail->>'reason' END AS structured_reason,
                        first_seen_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY idempotency_key ORDER BY first_seen_at ASC, id ASC
                        ) AS observation
                   FROM engine_actions
                  WHERE scope_id = axl_current_scope() AND rule = 'dequeue_note'
                    AND action_kind = 'note_dequeued' AND idempotency_key IS NOT NULL
             )
             SELECT structured_reason, COUNT(*) AS count
               FROM ranked_removals
              WHERE observation = 1 AND first_seen_at >= $1
              GROUP BY structured_reason",
        )
        .bind(since)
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
        let rows = sqlx::query(
            "WITH removals AS (
                 SELECT task_id, forge, host, repo_path, number, head_sha, idempotency_key,
                        COALESCE(CASE WHEN jsonb_typeof(detail->'at') = 'string'
                                 THEN (detail->>'at')::timestamptz END, first_seen_at) AS removed_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY forge, host, repo_path, number, idempotency_key
                            ORDER BY first_seen_at ASC, id ASC
                        ) AS observation
                   FROM engine_actions
                  WHERE scope_id = axl_current_scope() AND rule = 'dequeue_note'
                    AND action_kind = 'note_dequeued' AND idempotency_key IS NOT NULL
             )
             SELECT r.task_id, r.forge, r.host, r.repo_path, r.number, r.head_sha,
                    COUNT(DISTINCT r.idempotency_key) AS event_count,
                    MAX(r.removed_at) AS latest_at
               FROM removals r
               JOIN task_prs p ON p.task_id = r.task_id AND p.scope_id = axl_current_scope()
                    AND p.repo = r.repo_path AND p.number = r.number AND p.head_sha = r.head_sha
              WHERE r.observation = 1 AND r.removed_at >= $1
              GROUP BY r.task_id, r.forge, r.host, r.repo_path, r.number, r.head_sha
             HAVING COUNT(DISTINCT r.idempotency_key) >= 2",
        )
        .bind(since)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(crate::store::RepeatedDequeue {
                    task_id: row.try_get("task_id")?,
                    key: PrKey {
                        forge: row.try_get("forge")?,
                        host: row.try_get("host")?,
                        repo_path: row.try_get("repo_path")?,
                        number: row.try_get("number")?,
                    },
                    head_sha: row.try_get("head_sha")?,
                    count: row.try_get("event_count")?,
                    latest_at: row.try_get("latest_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn latest_engine_actions_for_task(
        &self,
        task: Uuid,
    ) -> StoreResult<Vec<EngineAction>> {
        let rows = sqlx::query(concat!(
            "SELECT DISTINCT ON (forge, host, repo_path, number, rule) ",
            action_cols!(),
            " FROM engine_actions
              WHERE task_id = $1
              ORDER BY forge, host, repo_path, number, rule, last_seen_at DESC, id DESC"
        ))
        .bind(task)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(action_from).collect()
    }

    pub(super) async fn put_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "INSERT INTO engine_marks
                 (id, forge, host, repo_path, number, head_sha, rule, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(m.detail)
        .bind(m.now)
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
        let mut tx = begin(&self.db).await?;
        for m in marks {
            sqlx::query(
                "INSERT INTO engine_marks
                     (id, forge, host, repo_path, number, head_sha, rule, detail, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule)
                 DO UPDATE SET detail = excluded.detail",
            )
            .bind(Uuid::now_v7())
            .bind(&m.key.forge)
            .bind(&m.key.host)
            .bind(&m.key.repo_path)
            .bind(m.key.number)
            .bind(m.head_sha)
            .bind(m.rule)
            .bind(m.detail)
            .bind(m.now)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO engine_work
                 (id, forge, host, repo_path, number, reason, priority, origin, origin_detail,
                  state, not_before, attempts, requeue, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $9, $10, $11, 'queued', $7, 0, false, $8, $8)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 priority = CASE WHEN engine_work.state = 'leased' THEN engine_work.priority
                                 ELSE GREATEST(engine_work.priority, excluded.priority) END,
                 origin = CASE WHEN engine_work.state = 'queued'
                                    AND excluded.priority >= engine_work.priority
                               THEN excluded.origin ELSE engine_work.origin END,
                 origin_detail = CASE WHEN engine_work.state = 'queued'
                                           AND excluded.priority >= engine_work.priority
                                      THEN excluded.origin_detail ELSE engine_work.origin_detail END,
                 next_priority = CASE WHEN engine_work.state = 'leased'
                                      THEN GREATEST(COALESCE(engine_work.next_priority, -1), excluded.priority)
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
                                   THEN LEAST(engine_work.not_before, excluded.not_before)
                                   ELSE engine_work.not_before END,
                 requeue = CASE WHEN engine_work.state = 'leased' THEN true ELSE engine_work.requeue END,
                 updated_at = CASE WHEN engine_work.state = 'leased' OR excluded.reason = 'nudge'
                                   THEN excluded.updated_at ELSE engine_work.updated_at END",
        )
        .bind(Uuid::now_v7())
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.reason.as_str())
        .bind(w.not_before)
        .bind(w.now)
        .bind(int4(w.origin.priority()))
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
        let mut tx = begin(&self.db).await?;
        // Without the lock two READ COMMITTED inserts of different rules both count below
        // the cap; under it each statement's snapshot sees the other's committed round.
        // Per PR: the count is per PR, so other PRs need not wait.
        sqlx::query(
            "SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id')
                 || '/' || $2 || '/' || $3 || '/' || $4 || '/' || $5::text))",
        )
        .bind(ROUND_CAP_LOCK)
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .execute(&mut *tx)
        .await?;
        let n = sqlx::query(
            "INSERT INTO engine_marks
                 (id, forge, host, repo_path, number, head_sha, rule, detail, created_at)
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9
              WHERE (SELECT count(*) FROM engine_marks
                      WHERE forge = $2 AND host = $3 AND repo_path = $4 AND number = $5
                        AND rule = ANY($10)
                        AND head_sha LIKE 'round:%' AND head_sha NOT LIKE '%:create%') < $11
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(m.detail)
        .bind(m.now)
        .bind(rules)
        .bind(cap)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn update_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "UPDATE engine_marks SET detail = $1
              WHERE forge = $2 AND host = $3 AND repo_path = $4 AND number = $5
                AND head_sha = $6 AND rule = $7 AND detail IS DISTINCT FROM $1",
        )
        .bind(m.detail)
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

    pub(super) async fn engine_marks_of(&self, keys: &[PrKey]) -> StoreResult<Vec<EngineMark>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let forges: Vec<&str> = keys.iter().map(|k| k.forge.as_str()).collect();
        let hosts: Vec<&str> = keys.iter().map(|k| k.host.as_str()).collect();
        let repos: Vec<&str> = keys.iter().map(|k| k.repo_path.as_str()).collect();
        let numbers: Vec<i64> = keys.iter().map(|k| k.number).collect();
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE (forge, host, repo_path, number) IN (
                    SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::bigint[]))
              ORDER BY created_at, id",
        )
        .bind(forges)
        .bind(hosts)
        .bind(repos)
        .bind(numbers)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: r.try_get("detail")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn merge_engine_mark(&self, m: &EngineMarkWrite<'_>) -> StoreResult<()> {
        let patch = crate::store::engine_mark_patch(m.detail);
        let mut tx = begin(&self.db).await?;
        // One statement: the members set are merged into the row as it is at the write
        // (`||` keeps every member the patch does not name; a non-object detail is
        // replaced), so a change to another member made meanwhile stays.
        sqlx::query(
            "INSERT INTO engine_marks
                 (id, forge, host, repo_path, number, head_sha, rule, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO UPDATE
                 SET detail = CASE WHEN jsonb_typeof(engine_marks.detail) = 'object'
                                   THEN engine_marks.detail || excluded.detail
                                   ELSE excluded.detail END",
        )
        .bind(Uuid::now_v7())
        .bind(&m.key.forge)
        .bind(&m.key.host)
        .bind(&m.key.repo_path)
        .bind(m.key.number)
        .bind(m.head_sha)
        .bind(m.rule)
        .bind(&patch)
        .bind(m.now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn engine_marks(&self, key: &PrKey) -> StoreResult<Vec<EngineMark>> {
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE forge = $1 AND host = $2 AND repo_path = $3 AND number = $4
              ORDER BY created_at, id",
        )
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
                    detail: r.try_get("detail")?,
                    created_at: r.try_get("created_at")?,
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
        let forges: Vec<&str> = keys.iter().map(|k| k.forge.as_str()).collect();
        let hosts: Vec<&str> = keys.iter().map(|k| k.host.as_str()).collect();
        let repos: Vec<&str> = keys.iter().map(|k| k.repo_path.as_str()).collect();
        let numbers: Vec<i64> = keys.iter().map(|k| k.number).collect();
        let rows = sqlx::query(concat!(
            "SELECT DISTINCT ON (forge, host, repo_path, number) ",
            action_cols!(),
            " FROM engine_actions
              WHERE rule = $1
                AND (forge, host, repo_path, number) IN (
                    SELECT * FROM unnest($2::text[], $3::text[], $4::text[], $5::bigint[]))
              ORDER BY forge, host, repo_path, number, last_seen_at DESC, id DESC"
        ))
        .bind(rule)
        .bind(&forges)
        .bind(&hosts)
        .bind(&repos)
        .bind(&numbers)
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
        // Each PR as one `forge host repo number` word.
        let wanted: Vec<String> = keys
            .iter()
            .map(|k| format!("{} {} {} {}", k.forge, k.host, k.repo_path, k.number))
            .collect();
        let rows = sqlx::query(
            "SELECT forge, host, repo_path, number, head_sha, rule, detail, created_at
               FROM engine_marks
              WHERE rule = $1
                AND (forge || ' ' || host || ' ' || repo_path || ' ' || number::text) = ANY($2)
              ORDER BY created_at, id",
        )
        .bind(rule)
        .bind(&wanted)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(EngineMark {
                    key: key_from(r)?,
                    head_sha: r.try_get("head_sha")?,
                    rule: r.try_get("rule")?,
                    detail: r.try_get("detail")?,
                    created_at: r.try_get("created_at")?,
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
        let rows = sqlx::query(
            "SELECT m.forge, m.host, m.repo_path, m.number, m.head_sha, m.rule, m.detail,
                    m.created_at
               FROM engine_marks m
               JOIN tasks t ON t.id::text = m.detail->>'task'
              WHERE m.rule = $1 AND m.forge = $2 AND m.host = $3 AND m.repo_path = $4
                AND t.status NOT IN ('done', 'cancelled')
              ORDER BY m.created_at, m.id",
        )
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
                    detail: r.try_get("detail")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn ended_followup_prs(
        &self,
    ) -> StoreResult<Vec<(crate::domain::TaskId, PrKey)>> {
        // `task_prs.repo` is the lowercased `owner/name` (`project::row_repo`).
        let rows = sqlx::query(
            r"SELECT DISTINCT p.task_id, m.forge, m.host, m.repo_path, m.number
                FROM engine_marks m
                JOIN task_prs p
                  ON p.scope_id = m.scope_id AND p.repo = lower(m.repo_path)
                 AND p.number = m.number
               WHERE m.rule LIKE 'pr\_followup:%' ESCAPE '\'
                 AND m.head_sha LIKE 'round:%' AND m.head_sha NOT LIKE '%:create%'
                 AND m.detail -> 'closed' IS DISTINCT FROM 'true'::jsonb
                 AND p.state IN ('merged', 'closed')
               ORDER BY m.repo_path, m.number",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let task: Uuid = r.try_get("task_id")?;
                Ok((task.into(), key_from(r)?))
            })
            .collect()
    }

    pub(super) async fn upsert_shadow_diff(
        &self,
        d: &ShadowDiffWrite<'_>,
    ) -> StoreResult<ShadowDiff> {
        let mut tx = begin(&self.db).await?;
        // One upsert: the `CASE` is the rule. The same comparison only counts; a changed one
        // replaces the row's verdict and reasons and starts counting again.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_shadow_diffs
                 (id, forge, host, repo_path, number, head_sha, rule, task_id, verdict,
                  engine_decision, engine_reason, old_reason, engine_action_id, first_seen_at,
                  last_seen_at, seen_count, engine_kind, old_kind)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14, 1, $15, $16)
             ON CONFLICT (scope_id, forge, host, repo_path, number, head_sha, rule) DO UPDATE SET
                 seen_count = CASE
                     WHEN engine_shadow_diffs.verdict = excluded.verdict
                      AND engine_shadow_diffs.engine_reason = excluded.engine_reason
                      AND engine_shadow_diffs.old_reason = excluded.old_reason
                      AND engine_shadow_diffs.engine_kind IS NOT DISTINCT FROM excluded.engine_kind
                      AND engine_shadow_diffs.old_kind IS NOT DISTINCT FROM excluded.old_kind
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
        .bind(Uuid::now_v7())
        .bind(&d.key.forge)
        .bind(&d.key.host)
        .bind(&d.key.repo_path)
        .bind(d.key.number)
        .bind(d.head_sha)
        .bind(d.rule)
        .bind(d.task_id)
        .bind(d.verdict.as_str())
        .bind(d.engine_decision.as_str())
        .bind(d.engine_reason)
        .bind(d.old_reason)
        .bind(d.engine_action_id)
        .bind(d.now)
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
        // The decision row's first sighting is when the engine decided; it is read here,
        // not stored on the diff, so a pruned row leaves it unknown.
        let rows = sqlx::query(concat!(
            "SELECT ",
            diff_cols!(),
            ", (SELECT a.first_seen_at FROM engine_actions a
                 WHERE a.id = engine_shadow_diffs.engine_action_id) AS decided_at
               FROM engine_shadow_diffs
              WHERE ($1::text IS NULL OR verdict = $1) AND ($2::text IS NULL OR repo_path = $2)
                AND ($3::text IS NULL OR rule = $3 OR starts_with(rule, $3 || ':'))
                AND ($5::timestamptz IS NULL OR (first_seen_at, id) < ($5, $6::uuid))
              ORDER BY CASE WHEN $7::boolean THEN first_seen_at END DESC,
                       CASE WHEN $7::boolean THEN id END DESC, last_seen_at DESC, id DESC
              LIMIT $4"
        ))
        .bind(f.verdict.map(|v| v.as_str()))
        .bind(f.repo_path.as_deref())
        .bind(f.rule.as_deref())
        .bind(f.row_limit())
        .bind(f.before.map(|(t, _)| t))
        .bind(f.before.map(|(_, id)| id))
        .bind(f.by_first_seen)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let mut d = diff_from(r)?;
                d.decided_at = r.try_get("decided_at")?;
                Ok(d)
            })
            .collect()
    }
}

/// The insert of one observe-log row; a second insert of the same id does nothing.
fn observation_insert<'q>(
    o: &'q NewEngineObservation<'q>,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(
        "INSERT INTO engine_observations
             (id, forge, host, repo_path, number, reason, attempt, started_at, finished_at,
              duration_ms, outcome, error_class, error, prs_read, written, truncated, origin,
              origin_detail, reads)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                 $18, $19)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(o.id)
    .bind(&o.key.forge)
    .bind(&o.key.host)
    .bind(&o.key.repo_path)
    .bind(o.key.number)
    .bind(o.reason.as_str())
    .bind(int4(o.attempt))
    .bind(o.started_at)
    .bind(o.finished_at)
    .bind(o.duration_ms.max(0))
    .bind(o.outcome.as_str())
    .bind(o.error_class)
    .bind(o.error.map(cut_observation_error))
    .bind(int4(o.prs_read))
    .bind(int4(o.written))
    .bind(o.truncated)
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

fn observation_from(r: &PgRow) -> StoreResult<EngineObservation> {
    Ok(EngineObservation {
        id: r.try_get("id")?,
        key: key_from(r)?,
        reason: parse_text(r.try_get("reason")?)?,
        attempt: i64::from(r.try_get::<i32, _>("attempt")?),
        started_at: r.try_get("started_at")?,
        finished_at: r.try_get("finished_at")?,
        duration_ms: r.try_get("duration_ms")?,
        outcome: parse_text(r.try_get("outcome")?)?,
        error_class: r.try_get("error_class")?,
        error: r.try_get("error")?,
        prs_read: i64::from(r.try_get::<i32, _>("prs_read")?),
        written: i64::from(r.try_get::<i32, _>("written")?),
        truncated: r.try_get("truncated")?,
        source: source_from(r)?,
    })
}

/// An `i64` count as the `integer` column takes it, saturating.
fn int4(n: i64) -> i32 {
    i32::try_from(n).unwrap_or(if n < 0 { 0 } else { i32::MAX })
}

impl PostgresStore {
    pub(super) async fn record_engine_observation(
        &self,
        o: &NewEngineObservation<'_>,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        observation_insert(o).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn record_engine_pass(
        &self,
        pass: &crate::store::EnginePass,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "INSERT INTO rollup_state (domain, version, cursor, rebuilt_at, host, role)
             VALUES ($1, 1, NULL, $2, $3, $4)
             ON CONFLICT (scope_id, domain) DO UPDATE SET rebuilt_at = excluded.rebuilt_at,
                 host = excluded.host, role = excluded.role",
        )
        .bind(crate::store::ENGINE_PASS)
        .bind(pass.at)
        .bind(&pass.host)
        .bind(&pass.role)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn last_engine_pass(&self) -> StoreResult<Option<crate::store::EnginePass>> {
        let row = sqlx::query(
            "SELECT rebuilt_at, host, role FROM rollup_state
              WHERE scope_id = axl_current_scope() AND domain = $1",
        )
        .bind(crate::store::ENGINE_PASS)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(crate::store::EnginePass {
                at: r.try_get("rebuilt_at")?,
                host: r.try_get::<Option<String>, _>("host")?.unwrap_or_default(),
                role: r.try_get::<Option<String>, _>("role")?.unwrap_or_default(),
            })
        })
        .transpose()
    }

    pub(super) async fn latest_engine_observations(&self) -> StoreResult<Vec<EngineObservation>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            observation_cols!(),
            // Each repo's newest row through `engine_observations_repo`, one probe per repo,
            // instead of numbering every row the retention keeps.
            " FROM (SELECT o.* FROM (SELECT DISTINCT forge, host, repo_path
                                        FROM engine_observations WHERE number = 0) k
                      CROSS JOIN LATERAL (
                           SELECT i.* FROM engine_observations i
                            WHERE i.forge = k.forge AND i.host = k.host
                              AND i.repo_path = k.repo_path AND i.number = 0
                            ORDER BY i.finished_at DESC, i.id DESC LIMIT 1) o) latest
              ORDER BY repo_path, host, forge"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(observation_from).collect()
    }

    pub(super) async fn engine_observation_tally(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<ObservationTally>> {
        let rows: Vec<(String, Option<String>, Option<String>, i64)> = sqlx::query_as(
            "SELECT outcome, error_class, origin, COUNT(*) AS n FROM engine_observations
              WHERE finished_at >= $1
              GROUP BY outcome, error_class, origin
              ORDER BY n DESC, outcome, COALESCE(error_class, ''), COALESCE(origin, '')",
        )
        .bind(since)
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
        let rows = sqlx::query(concat!(
            "SELECT ",
            work_cols!(),
            " FROM engine_work
              ORDER BY CASE WHEN state = 'leased' THEN 0 ELSE 1 END, priority DESC, not_before,
                       repo_path, number, id
              LIMIT $1"
        ))
        .bind(i64::from(limit.min(ENGINE_WORK_LIST_MAX)))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(work_from).collect()
    }

    pub(super) async fn engine_snapshot_counts(&self) -> StoreResult<Vec<RepoSnapshotCount>> {
        let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT forge, host, repo_path, COUNT(*),
                    COUNT(*) FILTER (WHERE state = 'open')
               FROM pr_snapshots
              GROUP BY forge, host, repo_path
              ORDER BY repo_path, host, forge",
        )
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
