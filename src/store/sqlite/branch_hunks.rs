//! Each task branch's changed hunks at its latest head (`store::branch_hunks`).

use sqlx::Row;

use crate::domain::TaskId;
use crate::store::{BranchHunks, BranchHunksWrite, HunkSource, StoreError, StoreResult};

use super::SqliteStore;
use super::common::{ts, uuid_of};

impl SqliteStore {
    pub(super) async fn record_branch_hunks(&self, w: &BranchHunksWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let hunks =
            serde_json::to_string(w.set).map_err(|e| StoreError::Corrupt(format!("hunks: {e}")))?;
        let mut tx = self.db.write().await?;
        // The rule is the `WHERE`: another head not older than the stored set; the same head
        // from the same source, read no earlier (a retargeted PR's new merge base); or the
        // same head from the hook over a PR's patches whenever it was read (a webhook-driven PR
        // read can land between the hook's read and its report). The later read time stays,
        // so an older read of another head never replaces a head seen since.
        let done = sqlx::query(
            "INSERT INTO task_branch_hunks
                    (scope_id, task_id, branch, head, source, hunks, observed_at, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
              WHERE EXISTS (SELECT 1 FROM tasks WHERE scope_id = ?1 AND id = ?2)
             ON CONFLICT (scope_id, task_id, branch) DO UPDATE
                SET head = excluded.head, source = excluded.source, hunks = excluded.hunks,
                    observed_at = MAX(task_branch_hunks.observed_at, excluded.observed_at),
                    updated_at = excluded.updated_at
              WHERE (task_branch_hunks.head <> excluded.head
                     AND task_branch_hunks.observed_at <= excluded.observed_at)
                 OR (task_branch_hunks.head = excluded.head
                     AND excluded.source = task_branch_hunks.source
                     AND task_branch_hunks.observed_at <= excluded.observed_at)
                 OR (task_branch_hunks.head = excluded.head
                     AND excluded.source = 'hook' AND task_branch_hunks.source = 'pr')",
        )
        .bind(in_scope)
        .bind(w.task.to_string())
        .bind(w.branch)
        .bind(w.head)
        .bind(w.source.as_str())
        .bind(hunks)
        .bind(ts::enc(w.observed))
        .bind(ts::enc(w.now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done > 0)
    }

    pub(super) async fn task_branch_hunks(&self, task: TaskId) -> StoreResult<Vec<BranchHunks>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT task_id, branch, head, source, hunks, observed_at, updated_at
               FROM task_branch_hunks
              WHERE scope_id = ?1 AND task_id = ?2
              ORDER BY branch",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                let task: String = r.try_get("task_id")?;
                let source: String = r.try_get("source")?;
                let hunks: String = r.try_get("hunks")?;
                let observed: String = r.try_get("observed_at")?;
                let updated: String = r.try_get("updated_at")?;
                Ok(BranchHunks {
                    task: uuid_of(&task)?,
                    branch: r.try_get("branch")?,
                    head: r.try_get("head")?,
                    source: HunkSource::parse(&source)
                        .ok_or_else(|| StoreError::Corrupt(format!("hunk source {source}")))?,
                    set: serde_json::from_str(&hunks)
                        .map_err(|e| StoreError::Corrupt(format!("hunks: {e}")))?,
                    observed_at: ts::dec(&observed)?,
                    updated_at: ts::dec(&updated)?,
                })
            })
            .collect()
    }
}
