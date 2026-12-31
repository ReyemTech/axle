//! Delivery merges on Postgres (see `store::delivery_merges`). A writer holds the scope's
//! `DELIVERY_MERGES_LOCK`, so two merges recorded at once relink one after the other.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::delivery::followups::{
    FOLLOWUP_WINDOW, FollowUp, FollowupKind, FollowupLink, MergeFacts, MergedByKind, relink,
};
use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DAY_US, DeliveryMerge, DeliveryMergeFilter, DeliveryMergeHunkRange, DeliveryMergeWrite,
    FollowupDay, MergeOutcome, StoreError, StoreResult, add_ranges, add_task_pairs, axle_merged_by,
    base_hunks_text, hunk_of, link_text, merged_row, refs_of, refs_text, stale_write,
};

use super::PostgresStore;
use super::common::{begin, scope_lock};

/// Serialises the writers of one scope's merges ("axld").
pub(super) const DELIVERY_MERGES_LOCK: i32 = 0x6178_6c64;

/// The `delivery_merges` columns `merge_from` reads.
macro_rules! merge_cols {
    () => {
        "project_id, repo, number, title, merge_sha, merged_at, merged_by_kind, is_release,
         is_revert, reverts_sha, reverts_number, followup_of_number, followup_kind,
         followup_link, followup_link_of, followup_hunk_of, refs_numbers"
    };
}

fn merge_from(row: &PgRow) -> StoreResult<DeliveryMerge> {
    let kind: &str = row.try_get("merged_by_kind")?;
    let of: Option<i64> = row.try_get("followup_of_number")?;
    let fk: Option<&str> = row.try_get("followup_kind")?;
    let link: Option<&str> = row.try_get("followup_link")?;
    let link_of: Option<i64> = row.try_get("followup_link_of")?;
    let hunk_of: Option<i64> = row.try_get("followup_hunk_of")?;
    Ok(DeliveryMerge {
        project_id: row
            .try_get::<Option<Uuid>, _>("project_id")?
            .map(ProjectId::from),
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        title: row.try_get("title")?,
        merge_sha: row.try_get("merge_sha")?,
        merged_at: row.try_get("merged_at")?,
        merged_by_kind: MergedByKind::parse(kind)
            .ok_or_else(|| StoreError::Corrupt(format!("merged_by_kind {kind}")))?,
        is_release: row.try_get("is_release")?,
        is_revert: row.try_get("is_revert")?,
        reverts_sha: row.try_get("reverts_sha")?,
        reverts_number: row.try_get("reverts_number")?,
        followup: match (of, fk.and_then(FollowupKind::parse)) {
            (Some(of), Some(kind)) => Some(FollowUp {
                of,
                kind,
                // A link an older axl's relink left behind names another merge.
                link: link
                    .and_then(FollowupLink::parse)
                    .filter(|_| link_of == Some(of))
                    .or((hunk_of == Some(of)).then_some(FollowupLink::Hunk)),
            }),
            _ => None,
        },
        refs: refs_of(row.try_get("refs_numbers")?)?,
        files: Vec::new(),
    })
}

async fn files_of(c: &mut PgConnection, repo: &str, number: i64) -> StoreResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT path FROM delivery_merge_files WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2
         ORDER BY path",
    )
    .bind(repo)
    .bind(number)
    .fetch_all(&mut *c)
    .await?)
}

async fn merge_of(
    c: &mut PgConnection,
    repo: &str,
    number: i64,
) -> StoreResult<Option<DeliveryMerge>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        merge_cols!(),
        " FROM delivery_merges WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2"
    ))
    .bind(repo)
    .bind(number)
    .fetch_optional(&mut *c)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let mut m = merge_from(&row)?;
    m.files = files_of(c, repo, number).await?;
    Ok(Some(m))
}

/// The project of the task holding the PR, else of a project whose delivery repo or App
/// repository it is.
pub(super) async fn project_of(
    c: &mut PgConnection,
    repo: &str,
    number: i64,
) -> StoreResult<Option<ProjectId>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT COALESCE(
             (SELECT p.project_id FROM task_prs p
               WHERE p.scope_id = axl_current_scope() AND p.repo = $1 AND p.number = $2 LIMIT 1),
             (SELECT d.project_id FROM project_delivery d
               WHERE d.scope_id = axl_current_scope() AND lower(d.repo) = $1 ORDER BY d.project_id LIMIT 1),
             (SELECT f.project_id FROM project_forge_repos f
               WHERE f.scope_id = axl_current_scope() AND lower(f.full_name) = $1 AND f.visible
               ORDER BY f.project_id LIMIT 1))",
    )
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *c)
    .await?;
    Ok(id.map(ProjectId::from))
}

/// Who merged the PR by Axle's records (`store::axle_merged_by`).
pub(super) async fn axle_kind(
    c: &mut PgConnection,
    repo: &str,
    number: i64,
) -> StoreResult<MergedByKind> {
    let (auto, ui): (bool, bool) = sqlx::query_as(
        "SELECT
             EXISTS (SELECT 1 FROM task_events e
                      WHERE e.scope_id = axl_current_scope() AND e.kind = 'auto_merged'
                        AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                           WHERE p.scope_id = axl_current_scope() AND p.repo = $1)
                        AND jsonb_typeof(e.payload -> 'numbers') = 'array'
                        AND (e.payload -> 'numbers') @> to_jsonb($2::bigint))
             OR EXISTS (SELECT 1 FROM engine_actions a
                         WHERE a.scope_id = axl_current_scope() AND lower(a.repo_path) = $1
                           AND a.mode = 'live' AND a.outcome IN ('pending', 'done')
                           AND COALESCE((a.detail ->> 'owner')::boolean, false) = false
                           AND ((a.action_kind = 'merge_pr' AND a.number = $2)
                                OR (a.action_kind = 'merge_stack'
                                    AND (a.number = $2
                                         OR (jsonb_typeof(a.detail -> 'heads') = 'array'
                                             AND (a.detail -> 'heads')
                                                 @> jsonb_build_array(
                                                        jsonb_build_object('number', $2::bigint))))))),
             EXISTS (SELECT 1 FROM task_events e
                      WHERE e.scope_id = axl_current_scope() AND e.kind = 'merged_from_ui'
                        AND e.payload ->> 'number' = $2::text
                        AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                           WHERE p.scope_id = axl_current_scope() AND p.repo = $1
                                             AND p.number = $2))
             OR EXISTS (SELECT 1 FROM engine_actions a
                         WHERE a.scope_id = axl_current_scope() AND lower(a.repo_path) = $1
                           AND a.mode = 'live' AND a.outcome IN ('pending', 'done')
                           AND (a.detail ->> 'owner') = 'true'
                           AND ((a.action_kind = 'merge_pr' AND a.number = $2)
                                OR (a.action_kind = 'merge_stack'
                                    AND (a.number = $2
                                         OR (jsonb_typeof(a.detail -> 'heads') = 'array'
                                             AND (a.detail -> 'heads')
                                                 @> jsonb_build_array(
                                                        jsonb_build_object('number', $2::bigint)))))))
             OR EXISTS (SELECT 1 FROM pending_pr_merges m
                         WHERE m.scope_id = axl_current_scope()
                           AND m.pr_url IN (SELECT p.url FROM task_prs p
                                             WHERE p.scope_id = axl_current_scope() AND p.repo = $1
                                               AND p.number = $2))",
    )
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *c)
    .await?;
    Ok(axle_merged_by(auto, ui))
}

/// The repo's merges in `[from, to]`, with their files.
async fn facts_between(
    c: &mut PgConnection,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<Vec<DeliveryMerge>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        merge_cols!(),
        " FROM delivery_merges WHERE scope_id = axl_current_scope() AND repo = $1 AND merged_at >= $2
           AND merged_at <= $3 ORDER BY merged_at, number"
    ))
    .bind(repo)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *c)
    .await?;
    let mut out = rows
        .iter()
        .map(merge_from)
        .collect::<StoreResult<Vec<_>>>()?;
    let files: Vec<(i64, String)> = sqlx::query_as(
        "SELECT number, path FROM delivery_merge_files WHERE scope_id = axl_current_scope() AND repo = $1
           AND merged_at >= $2 AND merged_at <= $3 ORDER BY number, path",
    )
    .bind(repo)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *c)
    .await?;
    for (number, path) in files {
        if let Some(m) = out.iter_mut().find(|m| m.number == number) {
            m.files.push(path);
        }
    }
    Ok(out)
}

/// The recorded changed ranges of the repo's merges in `[from, to]` (`store::add_ranges`):
/// new-side rows and each merge's `base_hunks`.
async fn ranges_between(
    c: &mut PgConnection,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<(Vec<(i64, DeliveryMergeHunkRange)>, Vec<(i64, String)>)> {
    let new: Vec<(i64, String, i32, i32)> = sqlx::query_as(
        "SELECT h.number, h.path, h.start_line, h.end_line FROM delivery_merge_hunks h
          WHERE h.scope_id = axl_current_scope() AND h.repo = $1
            AND h.number IN (SELECT d.number FROM delivery_merges d
                              WHERE d.scope_id = axl_current_scope() AND d.repo = $1
                                AND d.merged_at >= $2 AND d.merged_at <= $3)",
    )
    .bind(repo)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *c)
    .await?;
    let base: Vec<(i64, String)> = sqlx::query_as(
        "SELECT number, base_hunks FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND repo = $1 AND merged_at >= $2
            AND merged_at <= $3 AND base_hunks IS NOT NULL",
    )
    .bind(repo)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *c)
    .await?;
    let line =
        |n: i32| u32::try_from(n).map_err(|_| StoreError::Corrupt("invalid hunk line".into()));
    let new = new
        .into_iter()
        .map(|(number, path, start, end)| {
            Ok((
                number,
                DeliveryMergeHunkRange {
                    path,
                    start_line: line(start)?,
                    end_line: line(end)?,
                },
            ))
        })
        .collect::<StoreResult<Vec<_>>>()?;
    Ok((new, base))
}

/// The task pairs among the repo's merges in `[from, to]`: `(fix, merge, fix task
/// created)` where the fix's task is a child or a `follow-up` of the merge's task
/// (`store::add_task_pairs`).
async fn task_pairs(
    c: &mut PgConnection,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<Vec<(i64, i64, OffsetDateTime)>> {
    Ok(sqlx::query_as(
        "WITH w AS (
             SELECT p.number, p.task_id FROM task_prs p
              WHERE p.scope_id = axl_current_scope() AND p.repo = $1
                AND p.number IN (SELECT d.number FROM delivery_merges d
                                  WHERE d.scope_id = axl_current_scope() AND d.repo = $1
                                    AND d.merged_at >= $2 AND d.merged_at <= $3))
         SELECT f.number, m.number, t.created_at
           FROM w f
           JOIN tasks t ON t.scope_id = axl_current_scope() AND t.id = f.task_id
           JOIN w m ON m.task_id <> f.task_id
          WHERE t.parent_id = m.task_id
             OR EXISTS (SELECT 1 FROM task_links l
                         WHERE l.scope_id = axl_current_scope() AND l.kind = 'follow-up'
                           AND l.task_id = f.task_id AND l.target_id = m.task_id)",
    )
    .bind(repo)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *c)
    .await?)
}

/// Records `w` inside the caller's transaction `tx`, which holds `DELIVERY_MERGES_LOCK`
/// (`Store::record_delivery_merge`).
pub(super) async fn record_merge(
    tx: &mut PgConnection,
    w: &DeliveryMergeWrite<'_>,
) -> StoreResult<()> {
    let seen: Option<Option<OffsetDateTime>> = sqlx::query_scalar(
        "SELECT observed_at FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
    )
    .bind(w.repo)
    .bind(w.number)
    .fetch_optional(&mut *tx)
    .await?;
    if stale_write(seen.flatten(), w.observed_at) {
        return Ok(());
    }
    let existing = merge_of(tx, w.repo, w.number).await?;
    let project = project_of(tx, w.repo, w.number).await?;
    let kind = match existing.as_ref().map(|e| e.merged_by_kind) {
        Some(k) if k != MergedByKind::Forge => k,
        _ if w.merged_by.is_some() => MergedByKind::Forge,
        _ => axle_kind(tx, w.repo, w.number).await?,
    };
    let row = merged_row(existing.as_ref(), w, project, kind);
    if existing.as_ref() == Some(&row) && w.hunks.is_none() && w.base_hunks.is_none() {
        if let Some(at) = w.observed_at {
            sqlx::query(
                "UPDATE delivery_merges SET observed_at = $3
                  WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
            )
            .bind(w.repo)
            .bind(w.number)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        return record_size(tx, w).await;
    }
    sqlx::query(
        "INSERT INTO delivery_merges (project_id, repo, number, title, merge_sha,
             merged_at, merged_by_kind, is_release, is_revert, reverts_sha, reverts_number,
             observed_at, refs_numbers)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (scope_id, repo, number) DO UPDATE SET
             project_id = excluded.project_id, title = excluded.title,
             merge_sha = excluded.merge_sha, merged_at = excluded.merged_at,
             merged_by_kind = excluded.merged_by_kind, is_release = excluded.is_release,
             is_revert = excluded.is_revert, reverts_sha = excluded.reverts_sha,
             reverts_number = excluded.reverts_number, refs_numbers = excluded.refs_numbers,
             observed_at = COALESCE(excluded.observed_at, delivery_merges.observed_at)",
    )
    .bind(row.project_id.map(|p| p.as_uuid()))
    .bind(&row.repo)
    .bind(row.number)
    .bind(&row.title)
    .bind(&row.merge_sha)
    .bind(row.merged_at)
    .bind(row.merged_by_kind.as_str())
    .bind(row.is_release)
    .bind(row.is_revert)
    .bind(&row.reverts_sha)
    .bind(row.reverts_number)
    .bind(w.observed_at)
    .bind(refs_text(&row.refs))
    .execute(&mut *tx)
    .await?;
    if existing.as_ref().map(|e| &e.files) != Some(&row.files) {
        // Ranges of the old file set go with it (a write with a patch sets them again).
        sqlx::query(
            "UPDATE delivery_merges SET base_hunks = NULL
              WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
        )
        .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM delivery_merge_hunks WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2")
            .bind(&row.repo).bind(row.number).execute(&mut *tx).await?;
        sqlx::query(
            "DELETE FROM delivery_merge_files WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
        )
                .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        for path in &row.files {
            sqlx::query(
                "INSERT INTO delivery_merge_files (repo, number, path, merged_at)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(&row.repo)
            .bind(row.number)
            .bind(path)
            .bind(row.merged_at)
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "UPDATE delivery_merge_files SET merged_at = $3
          WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
    )
    .bind(&row.repo)
    .bind(row.number)
    .bind(row.merged_at)
    .execute(&mut *tx)
    .await?;
    if let Some(hunks) = w.hunks {
        sqlx::query("DELETE FROM delivery_merge_hunks WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2")
            .bind(&row.repo).bind(row.number).execute(&mut *tx).await?;
        for h in crate::store::delivery_merges::unique_hunk_ranges(hunks) {
            sqlx::query("INSERT INTO delivery_merge_hunks (repo, number, path, start_line, end_line) VALUES ($1, $2, $3, $4, $5)")
                .bind(&row.repo).bind(row.number).bind(&h.path)
                .bind(i32::try_from(h.start_line).map_err(|_| StoreError::Corrupt("hunk start_line exceeds storage range".into()))?)
                .bind(i32::try_from(h.end_line).map_err(|_| StoreError::Corrupt("hunk end_line exceeds storage range".into()))?)
                .execute(&mut *tx).await?;
        }
    }
    if let Some(base) = w.base_hunks {
        sqlx::query(
            "UPDATE delivery_merges SET base_hunks = $3
              WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
        )
        .bind(&row.repo)
        .bind(row.number)
        .bind(base_hunks_text(base))
        .execute(&mut *tx)
        .await?;
    }
    record_size(tx, w).await?;
    relink_window(tx, &row.repo, row.merged_at).await
}

/// Writes `w`'s size and opened time; a part it does not carry keeps the stored one.
async fn record_size(tx: &mut PgConnection, w: &DeliveryMergeWrite<'_>) -> StoreResult<()> {
    if w.additions.is_none() && w.deletions.is_none() && w.opened_at.is_none() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE delivery_merges
            SET additions = COALESCE($3, additions), deletions = COALESCE($4, deletions),
                opened_at = COALESCE($5, opened_at)
          WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
    )
    .bind(w.repo)
    .bind(w.number)
    .bind(w.additions)
    .bind(w.deletions)
    .bind(w.opened_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Links again every merge of `repo` in `[from, from + FOLLOWUP_WINDOW]`: what each one
/// follows up now (`followups::relink`), with the window's task pairs. The caller holds
/// `DELIVERY_MERGES_LOCK`.
async fn relink_window(tx: &mut PgConnection, repo: &str, from: OffsetDateTime) -> StoreResult<()> {
    let near = facts_between(tx, repo, from - FOLLOWUP_WINDOW, from + FOLLOWUP_WINDOW).await?;
    let pairs = task_pairs(tx, repo, from - FOLLOWUP_WINDOW, from + FOLLOWUP_WINDOW).await?;
    let (new, base) =
        ranges_between(tx, repo, from - FOLLOWUP_WINDOW, from + FOLLOWUP_WINDOW).await?;
    let mut facts: Vec<MergeFacts> = near.iter().map(DeliveryMerge::facts).collect();
    add_task_pairs(&mut facts, &pairs);
    add_ranges(&mut facts, new, base)?;
    for (number, link) in relink(&facts, from) {
        let stored = near
            .iter()
            .find(|m| m.number == number)
            .and_then(|m| m.followup);
        if stored == link {
            continue;
        }
        sqlx::query(
            "UPDATE delivery_merges SET followup_of_number = $3, followup_kind = $4,
                    followup_link = $5, followup_link_of = $6, followup_hunk_of = $7
              WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
        )
        .bind(repo)
        .bind(number)
        .bind(link.map(|l| l.of))
        .bind(link.map(|l| l.kind.as_str()))
        .bind(link_text(link))
        .bind(link_text(link).and(link.map(|l| l.of)))
        .bind(hunk_of(link))
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Relinks the window of each recorded merge of `merges` (`(repo, number)`), from its own
/// merge time: what it follows up, and what follows it up. Takes `DELIVERY_MERGES_LOCK`
/// unless `merges` is empty.
pub(super) async fn relink_merges(
    tx: &mut PgConnection,
    merges: &[(String, i64)],
) -> StoreResult<()> {
    if merges.is_empty() {
        return Ok(());
    }
    // Locked before the lookups: a merge recorded concurrently is either committed and
    // seen here, or recorded after this commit and sees the task change itself.
    scope_lock(tx, DELIVERY_MERGES_LOCK).await?;
    let mut at: Vec<(String, OffsetDateTime)> = Vec::new();
    for (repo, number) in merges {
        let m: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT merged_at FROM delivery_merges
              WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2",
        )
        .bind(repo)
        .bind(number)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(m) = m {
            at.push((repo.clone(), m));
        }
    }
    at.sort();
    at.dedup();
    for (repo, from) in at {
        relink_window(tx, &repo, from).await?;
    }
    Ok(())
}

/// Relinks the merged PRs `tasks` hold (`relink_merges`), after a change to their parent,
/// their `follow-up` links or their PRs, which decide a fix-forward's task link.
pub(super) async fn relink_tasks(tx: &mut PgConnection, tasks: &[TaskId]) -> StoreResult<()> {
    let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
    let prs: Vec<(String, i64)> = sqlx::query_as(
        "SELECT p.repo, p.number FROM task_prs p
          WHERE p.scope_id = axl_current_scope() AND p.number IS NOT NULL
            AND p.task_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    relink_merges(tx, &prs).await
}

/// `delivery_followup_days`' statement. Binds: since, until, project, the day in µs.
pub const FOLLOWUP_DAYS: &str = "WITH f AS (
         SELECT repo, followup_of_number AS number,
                bool_or(followup_kind = 'revert') AS reverted,
                bool_or(followup_kind = 'fix_forward') AS fixed_forward,
                bool_or(followup_kind = 'fix_forward'
                        AND followup_hunk_of = followup_of_number) AS fixed_by_hunk
           FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND followup_of_number IS NOT NULL
            AND merged_at >= $1
            AND (followup_kind = 'revert' OR followup_link_of = followup_of_number
                 OR followup_hunk_of = followup_of_number)
          GROUP BY repo, followup_of_number),
     p AS (
         SELECT repo, followup_of_number AS number, count(*) AS possible
           FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND followup_of_number IS NOT NULL
            AND merged_at >= $1
            AND followup_kind = 'fix_forward' AND followup_link_of IS NULL
            AND (followup_hunk_of IS NULL OR followup_hunk_of <> followup_of_number)
          GROUP BY repo, followup_of_number),
     m AS (
         SELECT m.repo, m.number,
                ((extract(epoch FROM ($2 - m.merged_at)) * 1000000)::bigint - 1) / $4
                    AS day
           FROM delivery_merges m
          WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
            AND m.merged_at >= $1 AND m.merged_at < $2
            AND ($3::uuid IS NULL OR EXISTS (
             SELECT 1 FROM projects p
              WHERE p.scope_id = axl_current_scope()
                AND (p.id = $3::uuid OR p.merged_into = $3::uuid)
                AND p.id = COALESCE(
                    (SELECT t.project_id FROM task_prs t
                      WHERE t.scope_id = axl_current_scope() AND t.repo = m.repo
                        AND t.number = m.number
                      LIMIT 1),
                    m.project_id))))
     SELECT m.day, count(*), count(f.number),
            count(*) FILTER (WHERE f.reverted), count(*) FILTER (WHERE f.fixed_forward),
            count(*) FILTER (WHERE f.fixed_by_hunk),
            COALESCE(SUM(p.possible), 0)::bigint,
            count(*) FILTER (WHERE EXISTS (
                SELECT 1 FROM delivery_merge_files mf
                 WHERE mf.scope_id = axl_current_scope() AND mf.repo = m.repo
                   AND mf.number = m.number))
       FROM m LEFT JOIN f ON f.repo = m.repo AND f.number = m.number
               LEFT JOIN p ON p.repo = m.repo AND p.number = m.number
      GROUP BY m.day ORDER BY m.day";

/// Project-filtered `delivery_followup_days`: resolve the linked task project and stored
/// fallback in one join pass, then match its canonical project alias. Binds: since, until,
/// project, the day in µs.
pub const FOLLOWUP_DAYS_FOR_PROJECT: &str = "WITH f AS (
         SELECT repo, followup_of_number AS number,
                bool_or(followup_kind = 'revert') AS reverted,
                bool_or(followup_kind = 'fix_forward') AS fixed_forward,
                bool_or(followup_kind = 'fix_forward'
                        AND followup_hunk_of = followup_of_number) AS fixed_by_hunk
           FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND followup_of_number IS NOT NULL
            AND merged_at >= $1
            AND (followup_kind = 'revert' OR followup_link_of = followup_of_number
                 OR followup_hunk_of = followup_of_number)
          GROUP BY repo, followup_of_number),
     p AS (
         SELECT repo, followup_of_number AS number, count(*) AS possible
           FROM delivery_merges
          WHERE scope_id = axl_current_scope() AND followup_of_number IS NOT NULL
            AND merged_at >= $1
            AND followup_kind = 'fix_forward' AND followup_link_of IS NULL
            AND (followup_hunk_of IS NULL OR followup_hunk_of <> followup_of_number)
          GROUP BY repo, followup_of_number),
     m AS (
         SELECT m.repo, m.number,
                ((extract(epoch FROM ($2 - m.merged_at)) * 1000000)::bigint - 1) / $4
                    AS day
           FROM delivery_merges m
           LEFT JOIN task_prs t
             ON t.scope_id = axl_current_scope() AND t.repo = m.repo AND t.number = m.number
           JOIN projects project
             ON project.scope_id = axl_current_scope()
            AND project.id = COALESCE(t.project_id, m.project_id)
            AND (project.id = $3::uuid OR project.merged_into = $3::uuid)
          WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
            AND m.merged_at >= $1 AND m.merged_at < $2)
     SELECT m.day, count(*), count(f.number),
            count(*) FILTER (WHERE f.reverted), count(*) FILTER (WHERE f.fixed_forward),
            count(*) FILTER (WHERE f.fixed_by_hunk),
            COALESCE(SUM(p.possible), 0)::bigint,
            count(*) FILTER (WHERE EXISTS (
                SELECT 1 FROM delivery_merge_files mf
                 WHERE mf.scope_id = axl_current_scope() AND mf.repo = m.repo
                   AND mf.number = m.number))
       FROM m LEFT JOIN f ON f.repo = m.repo AND f.number = m.number
               LEFT JOIN p ON p.repo = m.repo AND p.number = m.number
      GROUP BY m.day ORDER BY m.day";

impl PostgresStore {
    pub(super) async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<super::super::DeliveryMergeHunkRange>> {
        let rows = sqlx::query("SELECT path, start_line, end_line FROM delivery_merge_hunks WHERE scope_id = axl_current_scope() AND repo = $1 AND number = $2 ORDER BY path, start_line")
            .bind(repo).bind(number)
            .fetch_all(&mut *self.db.read().await?).await?;
        rows.iter()
            .map(|r| {
                Ok(super::super::DeliveryMergeHunkRange {
                    path: r.try_get("path")?,
                    start_line: u32::try_from(r.try_get::<i32, _>("start_line")?)
                        .map_err(|_| StoreError::Corrupt("invalid hunk start_line".into()))?,
                    end_line: u32::try_from(r.try_get::<i32, _>("end_line")?)
                        .map_err(|_| StoreError::Corrupt("invalid hunk end_line".into()))?,
                })
            })
            .collect()
    }

    pub(super) async fn record_delivery_merge(
        &self,
        w: &DeliveryMergeWrite<'_>,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        scope_lock(&mut tx, DELIVERY_MERGES_LOCK).await?;
        record_merge(&mut tx, w).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn delivery_merge(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Option<DeliveryMerge>> {
        merge_of(&mut *self.db.read().await?, repo, number).await
    }

    pub(super) async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        let rows = sqlx::query(
            "SELECT m.repo, m.number, m.merged_at,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'revert') AS reverted,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND (f.followup_link_of = f.followup_of_number
                                    OR f.followup_hunk_of = f.followup_of_number))
                        AS fixed_forward,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND f.followup_hunk_of = f.followup_of_number) AS fixed_by_hunk
               FROM delivery_merges m
              WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
                AND m.merged_at >= $1 AND m.merged_at < $2
                AND ($3::uuid IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = axl_current_scope()
                        AND (p.id = $3::uuid OR p.merged_into = $3::uuid)
                        AND p.id = COALESCE(
                            (SELECT t.project_id FROM task_prs t
                              WHERE t.scope_id = axl_current_scope() AND t.repo = m.repo
                                AND t.number = m.number
                              LIMIT 1),
                            m.project_id)))
              ORDER BY m.merged_at, m.repo, m.number",
        )
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.project.map(|p| p.as_uuid()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(MergeOutcome {
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    merged_at: r.try_get("merged_at")?,
                    reverted: r.try_get("reverted")?,
                    fixed_forward: r.try_get("fixed_forward")?,
                    fixed_by_hunk: r.try_get("fixed_by_hunk")?,
                })
            })
            .collect()
    }

    pub(super) async fn delivery_merge_outcomes_by_project(
        &self,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, MergeOutcome)>> {
        // The project the filtered read's `EXISTS` matches: the merge's project, or the
        // project it was merged into.
        let rows = sqlx::query(
            "SELECT COALESCE(p.merged_into, p.id) AS project, m.repo, m.number, m.merged_at,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'revert') AS reverted,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND (f.followup_link_of = f.followup_of_number
                                    OR f.followup_hunk_of = f.followup_of_number))
                        AS fixed_forward,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = axl_current_scope() AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND f.followup_hunk_of = f.followup_of_number) AS fixed_by_hunk
               FROM delivery_merges m
               JOIN projects p
                 ON p.scope_id = axl_current_scope()
                AND p.id = COALESCE(
                    (SELECT t.project_id FROM task_prs t
                      WHERE t.scope_id = axl_current_scope() AND t.repo = m.repo AND t.number = m.number
                      LIMIT 1),
                    m.project_id)
              WHERE m.scope_id = axl_current_scope() AND NOT m.is_release
                AND m.merged_at >= $1 AND m.merged_at < $2
              ORDER BY m.merged_at, m.repo, m.number",
        )
        .bind(since)
        .bind(until)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    ProjectId::from(r.try_get::<Uuid, _>("project")?),
                    MergeOutcome {
                        repo: r.try_get("repo")?,
                        number: r.try_get("number")?,
                        merged_at: r.try_get("merged_at")?,
                        reverted: r.try_get("reverted")?,
                        fixed_forward: r.try_get("fixed_forward")?,
                        fixed_by_hunk: r.try_get("fixed_by_hunk")?,
                    },
                ))
            })
            .collect()
    }

    /// `delivery_merge_outcomes` counted by whole day before `until` in SQL (see the SQLite
    /// backend); the day from the exact microsecond interval.
    pub(super) async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<FollowupDay>> {
        let statement = if filter.project.is_some() {
            FOLLOWUP_DAYS_FOR_PROJECT
        } else {
            FOLLOWUP_DAYS
        };
        let rows: Vec<crate::store::FollowupDayRow> = sqlx::query_as(statement)
            .bind(filter.since)
            .bind(filter.until)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(DAY_US)
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    days_before,
                    merges,
                    followed_up,
                    reverted,
                    fixed_forward,
                    fixed_by_hunk,
                    possible_followups,
                    file_records,
                )| FollowupDay {
                    days_before,
                    counts: crate::delivery::followups::FollowupCounts {
                        merges,
                        followed_up,
                        reverted,
                        fixed_forward,
                        fixed_by_hunk,
                        possible_followups,
                        file_records,
                    },
                },
            )
            .collect())
    }
}
