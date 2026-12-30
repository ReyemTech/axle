//! Delivery merges on SQLite (see `store::delivery_merges`). A write transaction is the
//! database's single writer, so the relink needs no lock of its own.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::delivery::followups::{
    FOLLOWUP_WINDOW, FollowUp, FollowupKind, FollowupLink, MergeFacts, MergedByKind, relink,
};
use crate::domain::{ProjectId, TaskId};
use crate::store::{
    DAY_US, DeliveryMerge, DeliveryMergeFilter, DeliveryMergeHunkRange, DeliveryMergeWrite,
    FollowupDay, FollowupDayRow, MergeOutcome, StoreError, StoreResult, add_ranges, add_task_pairs,
    axle_merged_by, base_hunks_text, hunk_of, link_text, merged_row, refs_of, refs_text,
    stale_write,
};

use super::SqliteStore;
use super::common::{opt_uuid, ts, uuid_of};

/// The `delivery_merges` columns `merge_from` reads.
macro_rules! merge_cols {
    () => {
        "project_id, repo, number, title, merge_sha, merged_at, merged_by_kind, is_release,
         is_revert, reverts_sha, reverts_number, followup_of_number, followup_kind,
         followup_link, followup_link_of, followup_hunk_of, refs_numbers"
    };
}

fn merge_from(row: &SqliteRow) -> StoreResult<DeliveryMerge> {
    let kind: &str = row.try_get("merged_by_kind")?;
    let of: Option<i64> = row.try_get("followup_of_number")?;
    let fk: Option<&str> = row.try_get("followup_kind")?;
    let link: Option<&str> = row.try_get("followup_link")?;
    let link_of: Option<i64> = row.try_get("followup_link_of")?;
    let hunk_of: Option<i64> = row.try_get("followup_hunk_of")?;
    Ok(DeliveryMerge {
        project_id: opt_uuid(row, "project_id")?,
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        title: row.try_get("title")?,
        merge_sha: row.try_get("merge_sha")?,
        merged_at: ts::dec(row.try_get("merged_at")?)?,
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

async fn files_of(
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    number: i64,
) -> StoreResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT path FROM delivery_merge_files WHERE scope_id = ?1 AND repo = ?2 AND number = ?3
         ORDER BY path",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(number)
    .fetch_all(&mut *c)
    .await?)
}

async fn merge_of(
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    number: i64,
) -> StoreResult<Option<DeliveryMerge>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        merge_cols!(),
        " FROM delivery_merges WHERE scope_id = ?1 AND repo = ?2 AND number = ?3"
    ))
    .bind(in_scope)
    .bind(repo)
    .bind(number)
    .fetch_optional(&mut *c)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let mut m = merge_from(&row)?;
    m.files = files_of(c, in_scope, repo, number).await?;
    Ok(Some(m))
}

/// The project of the task holding the PR, else of a project whose delivery repo or App
/// repository it is.
pub(super) async fn project_of(
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    number: i64,
) -> StoreResult<Option<ProjectId>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(
             (SELECT p.project_id FROM task_prs p
               WHERE p.scope_id = ?1 AND p.repo = ?2 AND p.number = ?3 LIMIT 1),
             (SELECT d.project_id FROM project_delivery d
               WHERE d.scope_id = ?1 AND lower(d.repo) = ?2 ORDER BY d.project_id LIMIT 1),
             (SELECT f.project_id FROM project_forge_repos f
               WHERE f.scope_id = ?1 AND lower(f.full_name) = ?2 AND f.visible = 1
               ORDER BY f.project_id LIMIT 1))",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *c)
    .await?;
    id.as_deref().map(uuid_of).transpose()
}

/// Who merged the PR by Axle's records (`store::axle_merged_by`).
pub(super) async fn axle_kind(
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    number: i64,
) -> StoreResult<MergedByKind> {
    let (auto, ui): (bool, bool) = sqlx::query_as(
        "SELECT
             EXISTS (SELECT 1 FROM task_events e
                      WHERE e.scope_id = ?1 AND e.kind = 'auto_merged'
                        AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                           WHERE p.scope_id = ?1 AND p.repo = ?2)
                        AND EXISTS (SELECT 1 FROM json_each(e.payload, '$.numbers') j
                                     WHERE j.value = ?3))
             OR EXISTS (SELECT 1 FROM engine_actions a
                         WHERE a.scope_id = ?1 AND lower(a.repo_path) = ?2 AND a.mode = 'live'
                           AND a.outcome IN ('pending', 'done')
                           AND COALESCE(json_extract(a.detail, '$.owner'), 0) = 0
                           AND ((a.action_kind = 'merge_pr' AND a.number = ?3)
                                OR (a.action_kind = 'merge_stack'
                                    AND (a.number = ?3
                                         OR EXISTS (SELECT 1 FROM json_each(a.detail, '$.heads') h
                                                     WHERE json_extract(h.value, '$.number')
                                                           = ?3))))),
             EXISTS (SELECT 1 FROM task_events e
                      WHERE e.scope_id = ?1 AND e.kind = 'merged_from_ui'
                        AND json_extract(e.payload, '$.number') = ?3
                        AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                           WHERE p.scope_id = ?1 AND p.repo = ?2
                                             AND p.number = ?3))
             OR EXISTS (SELECT 1 FROM engine_actions a
                         WHERE a.scope_id = ?1 AND lower(a.repo_path) = ?2 AND a.mode = 'live'
                           AND a.outcome IN ('pending', 'done')
                           AND json_extract(a.detail, '$.owner') = 1
                           AND ((a.action_kind = 'merge_pr' AND a.number = ?3)
                                OR (a.action_kind = 'merge_stack'
                                    AND (a.number = ?3
                                         OR EXISTS (SELECT 1 FROM json_each(a.detail, '$.heads') h
                                                     WHERE json_extract(h.value, '$.number')
                                                           = ?3)))))
             OR EXISTS (SELECT 1 FROM pending_pr_merges m
                         WHERE m.scope_id = ?1
                           AND m.pr_url IN (SELECT p.url FROM task_prs p
                                             WHERE p.scope_id = ?1 AND p.repo = ?2
                                               AND p.number = ?3))",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *c)
    .await?;
    Ok(axle_merged_by(auto, ui))
}

/// The repo's merges in `[from, to]`, with their files.
async fn facts_between(
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<Vec<DeliveryMerge>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        merge_cols!(),
        " FROM delivery_merges WHERE scope_id = ?1 AND repo = ?2 AND merged_at >= ?3
           AND merged_at <= ?4 ORDER BY merged_at, number"
    ))
    .bind(in_scope)
    .bind(repo)
    .bind(ts::enc(from))
    .bind(ts::enc(to))
    .fetch_all(&mut *c)
    .await?;
    let mut out = rows
        .iter()
        .map(merge_from)
        .collect::<StoreResult<Vec<_>>>()?;
    let files: Vec<(i64, String)> = sqlx::query_as(
        "SELECT number, path FROM delivery_merge_files WHERE scope_id = ?1 AND repo = ?2
           AND merged_at >= ?3 AND merged_at <= ?4 ORDER BY number, path",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(ts::enc(from))
    .bind(ts::enc(to))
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
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<(Vec<(i64, DeliveryMergeHunkRange)>, Vec<(i64, String)>)> {
    let new: Vec<(i64, String, i64, i64)> = sqlx::query_as(
        "SELECT h.number, h.path, h.start_line, h.end_line FROM delivery_merge_hunks h
          WHERE h.scope_id = ?1 AND h.repo = ?2
            AND h.number IN (SELECT d.number FROM delivery_merges d
                              WHERE d.scope_id = ?1 AND d.repo = ?2
                                AND d.merged_at >= ?3 AND d.merged_at <= ?4)",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(ts::enc(from))
    .bind(ts::enc(to))
    .fetch_all(&mut *c)
    .await?;
    let base: Vec<(i64, String)> = sqlx::query_as(
        "SELECT number, base_hunks FROM delivery_merges
          WHERE scope_id = ?1 AND repo = ?2 AND merged_at >= ?3 AND merged_at <= ?4
            AND base_hunks IS NOT NULL",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(ts::enc(from))
    .bind(ts::enc(to))
    .fetch_all(&mut *c)
    .await?;
    let line =
        |n: i64| u32::try_from(n).map_err(|_| StoreError::Corrupt("invalid hunk line".into()));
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
    c: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> StoreResult<Vec<(i64, i64, OffsetDateTime)>> {
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "WITH w AS (
             SELECT p.number, p.task_id FROM task_prs p
              WHERE p.scope_id = ?1 AND p.repo = ?2
                AND p.number IN (SELECT d.number FROM delivery_merges d
                                  WHERE d.scope_id = ?1 AND d.repo = ?2
                                    AND d.merged_at >= ?3 AND d.merged_at <= ?4))
         SELECT f.number, m.number, t.created_at
           FROM w f
           JOIN tasks t ON t.scope_id = ?1 AND t.id = f.task_id
           JOIN w m ON m.task_id <> f.task_id
          WHERE t.parent_id = m.task_id
             OR EXISTS (SELECT 1 FROM task_links l
                         WHERE l.scope_id = ?1 AND l.kind = 'follow-up'
                           AND l.task_id = f.task_id AND l.target_id = m.task_id)",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(ts::enc(from))
    .bind(ts::enc(to))
    .fetch_all(&mut *c)
    .await?;
    rows.into_iter()
        .map(|(f, m, at)| Ok((f, m, ts::dec(&at)?)))
        .collect()
}

/// Records `w` inside the caller's write transaction `tx` (`Store::record_delivery_merge`).
pub(super) async fn record_merge(
    tx: &mut SqliteConnection,
    in_scope: &str,
    w: &DeliveryMergeWrite<'_>,
) -> StoreResult<()> {
    let seen: Option<Option<String>> = sqlx::query_scalar(
        "SELECT observed_at FROM delivery_merges
          WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
    )
    .bind(in_scope)
    .bind(w.repo)
    .bind(w.number)
    .fetch_optional(&mut *tx)
    .await?;
    let seen = seen.flatten().as_deref().map(ts::dec).transpose()?;
    if stale_write(seen, w.observed_at) {
        return Ok(());
    }
    let existing = merge_of(tx, in_scope, w.repo, w.number).await?;
    let project = project_of(tx, in_scope, w.repo, w.number).await?;
    let kind = match existing.as_ref().map(|e| e.merged_by_kind) {
        Some(k) if k != MergedByKind::Forge => k,
        _ if w.merged_by.is_some() => MergedByKind::Forge,
        _ => axle_kind(tx, in_scope, w.repo, w.number).await?,
    };
    let row = merged_row(existing.as_ref(), w, project, kind);
    if existing.as_ref() == Some(&row) && w.hunks.is_none() && w.base_hunks.is_none() {
        if let Some(at) = w.observed_at {
            sqlx::query(
                "UPDATE delivery_merges SET observed_at = ?4
                  WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
            )
            .bind(in_scope)
            .bind(w.repo)
            .bind(w.number)
            .bind(ts::enc(at))
            .execute(&mut *tx)
            .await?;
        }
        return record_size(tx, in_scope, w).await;
    }
    sqlx::query(
        "INSERT INTO delivery_merges (scope_id, project_id, repo, number, title, merge_sha,
             merged_at, merged_by_kind, is_release, is_revert, reverts_sha, reverts_number,
             observed_at, refs_numbers)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT (scope_id, repo, number) DO UPDATE SET
             project_id = excluded.project_id, title = excluded.title,
             merge_sha = excluded.merge_sha, merged_at = excluded.merged_at,
             merged_by_kind = excluded.merged_by_kind, is_release = excluded.is_release,
             is_revert = excluded.is_revert, reverts_sha = excluded.reverts_sha,
             reverts_number = excluded.reverts_number, refs_numbers = excluded.refs_numbers,
             observed_at = COALESCE(excluded.observed_at, delivery_merges.observed_at)",
    )
    .bind(in_scope)
    .bind(row.project_id.map(|p| p.to_string()))
    .bind(&row.repo)
    .bind(row.number)
    .bind(&row.title)
    .bind(&row.merge_sha)
    .bind(ts::enc(row.merged_at))
    .bind(row.merged_by_kind.as_str())
    .bind(row.is_release)
    .bind(row.is_revert)
    .bind(&row.reverts_sha)
    .bind(row.reverts_number)
    .bind(w.observed_at.map(ts::enc))
    .bind(refs_text(&row.refs))
    .execute(&mut *tx)
    .await?;
    if existing.as_ref().map(|e| &e.files) != Some(&row.files) {
        // Ranges of the old file set go with it (a write with a patch sets them again).
        sqlx::query(
            "UPDATE delivery_merges SET base_hunks = NULL
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM delivery_merge_hunks WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM delivery_merge_files WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        for path in &row.files {
            sqlx::query(
                "INSERT INTO delivery_merge_files (scope_id, repo, number, path, merged_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(in_scope)
            .bind(&row.repo)
            .bind(row.number)
            .bind(path)
            .bind(ts::enc(row.merged_at))
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "UPDATE delivery_merge_files SET merged_at = ?4
          WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
    )
    .bind(in_scope)
    .bind(&row.repo)
    .bind(row.number)
    .bind(ts::enc(row.merged_at))
    .execute(&mut *tx)
    .await?;
    if let Some(hunks) = w.hunks {
        sqlx::query(
            "DELETE FROM delivery_merge_hunks WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(&row.repo)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        for h in crate::store::delivery_merges::unique_hunk_ranges(hunks) {
            sqlx::query("INSERT INTO delivery_merge_hunks (scope_id, repo, number, path, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
                .bind(in_scope).bind(&row.repo).bind(row.number).bind(&h.path)
                .bind(i64::from(h.start_line)).bind(i64::from(h.end_line))
                .execute(&mut *tx).await?;
        }
    }
    if let Some(base) = w.base_hunks {
        sqlx::query(
            "UPDATE delivery_merges SET base_hunks = ?4
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(&row.repo)
        .bind(row.number)
        .bind(base_hunks_text(base))
        .execute(&mut *tx)
        .await?;
    }
    record_size(tx, in_scope, w).await?;
    relink_window(tx, in_scope, &row.repo, row.merged_at).await
}

/// Writes `w`'s size and opened time; a part it does not carry keeps the stored one.
async fn record_size(
    tx: &mut SqliteConnection,
    in_scope: &str,
    w: &DeliveryMergeWrite<'_>,
) -> StoreResult<()> {
    if w.additions.is_none() && w.deletions.is_none() && w.opened_at.is_none() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE delivery_merges
            SET additions = COALESCE(?4, additions), deletions = COALESCE(?5, deletions),
                opened_at = COALESCE(?6, opened_at)
          WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
    )
    .bind(in_scope)
    .bind(w.repo)
    .bind(w.number)
    .bind(w.additions)
    .bind(w.deletions)
    .bind(w.opened_at.map(ts::enc))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Links again every merge of `repo` in `[from, from + FOLLOWUP_WINDOW]`: what each one
/// follows up now (`followups::relink`), with the window's task pairs.
async fn relink_window(
    tx: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    from: OffsetDateTime,
) -> StoreResult<()> {
    let near = facts_between(
        tx,
        in_scope,
        repo,
        from - FOLLOWUP_WINDOW,
        from + FOLLOWUP_WINDOW,
    )
    .await?;
    let pairs = task_pairs(
        tx,
        in_scope,
        repo,
        from - FOLLOWUP_WINDOW,
        from + FOLLOWUP_WINDOW,
    )
    .await?;
    let (new, base) = ranges_between(
        tx,
        in_scope,
        repo,
        from - FOLLOWUP_WINDOW,
        from + FOLLOWUP_WINDOW,
    )
    .await?;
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
            "UPDATE delivery_merges SET followup_of_number = ?4, followup_kind = ?5,
                    followup_link = ?6, followup_link_of = ?7, followup_hunk_of = ?8
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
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
/// merge time: what it follows up, and what follows it up.
pub(super) async fn relink_merges(
    tx: &mut SqliteConnection,
    in_scope: &str,
    merges: &[(String, i64)],
) -> StoreResult<()> {
    let mut at: Vec<(String, OffsetDateTime)> = Vec::new();
    for (repo, number) in merges {
        let m: Option<String> = sqlx::query_scalar(
            "SELECT merged_at FROM delivery_merges
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(repo)
        .bind(number)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(m) = m {
            at.push((repo.clone(), ts::dec(&m)?));
        }
    }
    at.sort();
    at.dedup();
    for (repo, from) in at {
        relink_window(tx, in_scope, &repo, from).await?;
    }
    Ok(())
}

/// Relinks the merged PRs `tasks` hold (`relink_merges`), after a change to their parent,
/// their `follow-up` links or their PRs, which decide a fix-forward's task link.
pub(super) async fn relink_tasks(
    tx: &mut SqliteConnection,
    in_scope: &str,
    tasks: &[TaskId],
) -> StoreResult<()> {
    let listed = serde_json::to_string(&tasks.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        .expect("strings serialize");
    let prs: Vec<(String, i64)> = sqlx::query_as(
        "SELECT p.repo, p.number FROM task_prs p
          WHERE p.scope_id = ?1 AND p.number IS NOT NULL
            AND p.task_id IN (SELECT value FROM json_each(?2))",
    )
    .bind(in_scope)
    .bind(listed)
    .fetch_all(&mut *tx)
    .await?;
    relink_merges(tx, in_scope, &prs).await
}

impl SqliteStore {
    pub(super) async fn delivery_merge_hunks(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Vec<super::super::DeliveryMergeHunkRange>> {
        let rows = sqlx::query("SELECT path, start_line, end_line FROM delivery_merge_hunks WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 ORDER BY path, start_line")
            .bind(self.db.scope()).bind(repo).bind(number)
            .fetch_all(&mut *self.db.read().await?).await?;
        rows.iter()
            .map(|r| {
                Ok(super::super::DeliveryMergeHunkRange {
                    path: r.try_get("path")?,
                    start_line: u32::try_from(r.try_get::<i64, _>("start_line")?)
                        .map_err(|_| StoreError::Corrupt("invalid hunk start_line".into()))?,
                    end_line: u32::try_from(r.try_get::<i64, _>("end_line")?)
                        .map_err(|_| StoreError::Corrupt("invalid hunk end_line".into()))?,
                })
            })
            .collect()
    }

    pub(super) async fn record_delivery_merge(
        &self,
        w: &DeliveryMergeWrite<'_>,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        record_merge(&mut tx, in_scope, w).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn delivery_merge(
        &self,
        repo: &str,
        number: i64,
    ) -> StoreResult<Option<DeliveryMerge>> {
        let in_scope = self.db.scope();
        merge_of(&mut *self.db.read().await?, in_scope, repo, number).await
    }

    pub(super) async fn delivery_merge_outcomes(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<MergeOutcome>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT m.repo, m.number, m.merged_at,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'revert') AS reverted,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND (f.followup_link_of = f.followup_of_number
                                    OR f.followup_hunk_of = f.followup_of_number))
                        AS fixed_forward,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND f.followup_hunk_of = f.followup_of_number) AS fixed_by_hunk
               FROM delivery_merges m
              WHERE m.scope_id = ?1 AND m.is_release = 0
                AND m.merged_at >= ?2 AND m.merged_at < ?3
                AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = ?1 AND (p.id = ?4 OR p.merged_into = ?4)
                        AND p.id = COALESCE(
                            (SELECT t.project_id FROM task_prs t
                              WHERE t.scope_id = ?1 AND t.repo = m.repo AND t.number = m.number
                              LIMIT 1),
                            m.project_id)))
              ORDER BY m.merged_at, m.repo, m.number",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(MergeOutcome {
                    repo: r.try_get("repo")?,
                    number: r.try_get("number")?,
                    merged_at: ts::dec(r.try_get("merged_at")?)?,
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
        let in_scope = self.db.scope();
        // The project the filtered read's `EXISTS` matches: the merge's project, or the
        // project it was merged into.
        let rows = sqlx::query(
            "SELECT COALESCE(p.merged_into, p.id) AS project, m.repo, m.number, m.merged_at,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'revert') AS reverted,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND (f.followup_link_of = f.followup_of_number
                                    OR f.followup_hunk_of = f.followup_of_number))
                        AS fixed_forward,
                    EXISTS (SELECT 1 FROM delivery_merges f
                             WHERE f.scope_id = ?1 AND f.repo = m.repo
                               AND f.followup_of_number = m.number
                               AND f.followup_kind = 'fix_forward'
                               AND f.followup_hunk_of = f.followup_of_number) AS fixed_by_hunk
               FROM delivery_merges m
               JOIN projects p
                 ON p.scope_id = ?1
                AND p.id = COALESCE(
                    (SELECT t.project_id FROM task_prs t
                      WHERE t.scope_id = ?1 AND t.repo = m.repo AND t.number = m.number
                      LIMIT 1),
                    m.project_id)
              WHERE m.scope_id = ?1 AND m.is_release = 0
                AND m.merged_at >= ?2 AND m.merged_at < ?3
              ORDER BY m.merged_at, m.repo, m.number",
        )
        .bind(in_scope)
        .bind(ts::enc(since))
        .bind(ts::enc(until))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    uuid_of(r.try_get("project")?)?,
                    MergeOutcome {
                        repo: r.try_get("repo")?,
                        number: r.try_get("number")?,
                        merged_at: ts::dec(r.try_get("merged_at")?)?,
                        reverted: r.try_get("reverted")?,
                        fixed_forward: r.try_get("fixed_forward")?,
                        fixed_by_hunk: r.try_get("fixed_by_hunk")?,
                    },
                ))
            })
            .collect()
    }

    /// `delivery_merge_outcomes` counted by whole day before `until` in SQL: the
    /// follow-ups of the window's merges grouped once (a follow-up is merged after what it
    /// follows up, so at or after `since`), joined, then summed per day. The day comes from
    /// whole seconds plus the stored six microsecond digits, so it is exact.
    pub(super) async fn delivery_followup_days(
        &self,
        filter: &DeliveryMergeFilter,
    ) -> StoreResult<Vec<FollowupDay>> {
        let in_scope = self.db.scope();
        let rows: Vec<FollowupDayRow> = sqlx::query_as(
            "WITH f AS (
                 SELECT repo, followup_of_number AS number,
                        MAX(followup_kind = 'revert') AS reverted,
                        MAX(followup_kind = 'fix_forward') AS fixed_forward,
                        MAX(followup_kind = 'fix_forward' AND followup_hunk_of = followup_of_number)
                            AS fixed_by_hunk
                   FROM delivery_merges
                  WHERE scope_id = ?1 AND followup_of_number IS NOT NULL AND merged_at >= ?2
                    AND (followup_kind = 'revert' OR followup_link_of = followup_of_number
                         OR followup_hunk_of = followup_of_number)
                  GROUP BY repo, followup_of_number),
             m AS (
                 SELECT m.repo, m.number,
                        ((CAST(strftime('%s', substr(?3, 1, 19)) AS INTEGER)
                          - CAST(strftime('%s', substr(m.merged_at, 1, 19)) AS INTEGER)) * 1000000
                         + CAST(substr(?3, 21, 6) AS INTEGER)
                         - CAST(substr(m.merged_at, 21, 6) AS INTEGER) - 1) / ?5 AS day
                   FROM delivery_merges m
                  WHERE m.scope_id = ?1 AND m.is_release = 0
                    AND m.merged_at >= ?2 AND m.merged_at < ?3
                AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = ?1 AND (p.id = ?4 OR p.merged_into = ?4)
                        AND p.id = COALESCE(
                            (SELECT t.project_id FROM task_prs t
                              WHERE t.scope_id = ?1 AND t.repo = m.repo AND t.number = m.number
                              LIMIT 1),
                            m.project_id))))
             SELECT m.day, COUNT(*), COUNT(f.number),
                    COALESCE(SUM(f.reverted), 0), COALESCE(SUM(f.fixed_forward), 0),
                    COALESCE(SUM(f.fixed_by_hunk), 0)
                    , COALESCE(SUM((SELECT COUNT(*) FROM delivery_merges p
                         WHERE p.scope_id = ?1 AND p.repo = m.repo AND p.followup_of_number = m.number
                           -- `+`: seek the follow-up index; on the repo's merges index this
                           -- read every later merge of the repo for each merge.
                           AND +p.merged_at >= ?2 AND p.followup_kind = 'fix_forward'
                           AND p.followup_link_of IS NULL
                           AND (p.followup_hunk_of IS NULL
                                OR p.followup_hunk_of <> p.followup_of_number))), 0)
                    , COALESCE(SUM(EXISTS (SELECT 1 FROM delivery_merge_files mf
                         WHERE mf.scope_id = ?1 AND mf.repo = m.repo AND mf.number = m.number)), 0)
               FROM m LEFT JOIN f ON f.repo = m.repo AND f.number = m.number
              GROUP BY m.day ORDER BY m.day",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .bind(DAY_US)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows.into_iter().map(followup_day).collect())
    }
}

pub(super) fn followup_day(
    (
        days_before,
        merges,
        followed_up,
        reverted,
        fixed_forward,
        fixed_by_hunk,
        possible_followups,
        file_records,
    ): FollowupDayRow,
) -> FollowupDay {
    FollowupDay {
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
    }
}
