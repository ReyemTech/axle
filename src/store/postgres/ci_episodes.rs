//! The CI failure episodes on Postgres (see `store::process_metrics::episodes`): the
//! writer's step in `observe_ci`, the rebuild and the flakes read. A writer holds the
//! domain's rollup lock shared, a rebuild exclusively, so the two never interleave.

use sqlx::PgConnection;
use time::OffsetDateTime;

use crate::domain::CiState;
use crate::store::rollup::{RollupDomain, RollupRebuilt};
use crate::store::{CiWrite, ProcessFlakes, ProcessMetricsFilter, StoreResult};

use super::rollup::lock_rollup_shared;

/// The episodes of the heads `$heads` names, from their CI observations (`$1` when `$heads`
/// uses it): each failing transition (a failing observation whose head's previous failing
/// or passing one was not failing) and the head's next transition, its recovery. The raw
/// flakes query's rules, written once per head instead of per read.
macro_rules! episodes_sql {
    ($heads:literal) => {
        concat!(
            "WITH timeline AS (
                SELECT o.id, o.task_id, o.repo, o.pr_number, o.head_sha, o.observed_at,
                       o.ci_state,
                       LAG(o.ci_state) OVER (
                           PARTITION BY o.repo, o.pr_number, o.head_sha
                           ORDER BY o.observed_at, o.id
                       ) AS previous
                  FROM process_observations o
                 WHERE o.scope_id = axl_current_scope() AND o.kind = 'ci'
                   AND o.ci_state IN ('failing', 'passing') ",
            $heads,
            "), transitions AS (
                SELECT id, task_id, repo, pr_number, head_sha, observed_at, ci_state,
                       LEAD(observed_at) OVER (
                           PARTITION BY repo, pr_number, head_sha ORDER BY observed_at, id
                       ) AS next_at
                  FROM timeline WHERE ci_state IS DISTINCT FROM previous
            )
            INSERT INTO ci_episodes (id, task_id, repo, pr_number, head_sha, started_at,
                                     recovered_at)
            SELECT id, task_id, repo, pr_number, head_sha, observed_at, next_at
              FROM transitions WHERE ci_state = 'failing'"
        )
    };
}

const EPISODES_ALL: &str = episodes_sql!("");
const EPISODES_TOUCHED: &str = episodes_sql!(
    "AND (o.repo, o.pr_number, o.head_sha) IN (
         SELECT repo, pr_number, head_sha FROM process_observations
          WHERE scope_id = axl_current_scope() AND kind = 'ci' AND observed_at >= $1)"
);

/// The flakes of every project in `[$1, $2]`: episodes that started in it, or started before
/// it and recovered in it; and the episodes that recovered in it.
pub const FLAKES_ALL: &str = "SELECT
        (SELECT COUNT(*) FROM ci_episodes
          WHERE scope_id = axl_current_scope() AND started_at BETWEEN $1 AND $2)
      + (SELECT COUNT(*) FROM ci_episodes
          WHERE scope_id = axl_current_scope() AND recovered_at BETWEEN $1 AND $2
            AND started_at < $1) AS failure_episodes,
        (SELECT COUNT(*) FROM ci_episodes
          WHERE scope_id = axl_current_scope() AND recovered_at BETWEEN $1 AND $2)
        AS recovered";

/// The flakes of every project in `filter`'s window, from the episodes. (A one-project
/// report reads the raw query: a head's observations can belong to tasks of several
/// projects, and a project's timeline is its own observations only.)
pub(super) async fn flakes(
    c: &mut PgConnection,
    filter: &ProcessMetricsFilter,
) -> StoreResult<ProcessFlakes> {
    let (failure_episodes, recovered): (i64, i64) = sqlx::query_as(FLAKES_ALL)
        .bind(filter.since)
        .bind(filter.now)
        .fetch_one(&mut *c)
        .await?;
    Ok(ProcessFlakes {
        failure_episodes,
        recovered,
    })
}

const EPISODES_HEAD: &str =
    episodes_sql!("AND o.repo = $1 AND o.pr_number = $2 AND o.head_sha = $3");

/// `observe_ci`'s step after it recorded a failing or passing observation of `w`'s head:
/// the head's episodes are recomputed from its observations, so an observation recorded
/// out of time order (two polls committing in the other order) lands where the raw query
/// sorts it. A head has few observations; `process_observations_head` finds them.
pub(super) async fn record(c: &mut PgConnection, w: &CiWrite) -> StoreResult<()> {
    if !matches!(w.state, CiState::Failing | CiState::Passing) {
        return Ok(());
    }
    lock_rollup_shared(c, RollupDomain::CiEpisodes).await?;
    sqlx::query(
        "DELETE FROM ci_episodes
          WHERE scope_id = axl_current_scope() AND repo = $1 AND pr_number = $2
            AND head_sha = $3",
    )
    .bind(&w.repo)
    .bind(w.number)
    .bind(&w.head_sha)
    .execute(&mut *c)
    .await?;
    sqlx::query(EPISODES_HEAD)
        .bind(&w.repo)
        .bind(w.number)
        .bind(&w.head_sha)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Recomputes the episodes of every head with a CI observation at or after `since` (every
/// head without one) and records the domain's state. The caller holds the domain's rollup
/// lock exclusively.
pub(super) async fn rebuild_ci_episodes(
    c: &mut PgConnection,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<RollupRebuilt> {
    let mut out = RollupRebuilt::default();
    match since {
        None => {
            sqlx::query("DELETE FROM ci_episodes WHERE scope_id = axl_current_scope()")
                .execute(&mut *c)
                .await?;
            out.rows = sqlx::query(EPISODES_ALL)
                .execute(&mut *c)
                .await?
                .rows_affected();
        }
        Some(since) => {
            let heads: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM (
                     SELECT DISTINCT repo, pr_number, head_sha FROM process_observations
                      WHERE scope_id = axl_current_scope() AND kind = 'ci'
                        AND observed_at >= $1) h",
            )
            .bind(since)
            .fetch_one(&mut *c)
            .await?;
            sqlx::query(
                "DELETE FROM ci_episodes
                  WHERE scope_id = axl_current_scope() AND (repo, pr_number, head_sha) IN (
                        SELECT repo, pr_number, head_sha FROM process_observations
                         WHERE scope_id = axl_current_scope() AND kind = 'ci'
                           AND observed_at >= $1)",
            )
            .bind(since)
            .execute(&mut *c)
            .await?;
            out.rows = sqlx::query(EPISODES_TOUCHED)
                .bind(since)
                .execute(&mut *c)
                .await?
                .rows_affected();
            out.buckets = Some(heads as u64);
        }
    }
    sqlx::query(
        "INSERT INTO rollup_state (domain, version, cursor, rebuilt_at)
         VALUES ($1, $2, (SELECT MAX(observed_at) FROM process_observations
                           WHERE scope_id = axl_current_scope() AND kind = 'ci'), $3)
         ON CONFLICT (scope_id, domain) DO UPDATE SET
             version = excluded.version, cursor = excluded.cursor,
             rebuilt_at = excluded.rebuilt_at",
    )
    .bind(RollupDomain::CiEpisodes.as_str())
    .bind(RollupDomain::CiEpisodes.version())
    .bind(now)
    .execute(&mut *c)
    .await?;
    Ok(out)
}
