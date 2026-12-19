//! Untracked PRs: open PRs in a connected repo that no task holds, and their adoption.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{DeliveryStage, PrLinkedBy, ProjectId, Task};
use crate::store::{
    AdoptRequest, PR_TITLE_MAX, StoreError, StoreResult, UntrackedPr, UntrackedSeen, cap_chars,
    pr_linked_event,
};

use super::SqliteStore;
use super::common::{insert_event, live_task, opt_uuid, task_from, ts, uuid_of, write_task_rows};

/// The `untracked_prs` columns `untracked_from` reads.
macro_rules! untracked_cols {
    () => {
        "project_id, repo, number, url, title, author, is_bot, head_ref,
     base_ref, head_sha, trouble, first_seen_at, last_seen_at, dismissed_at, adopted_task"
    };
}

fn untracked_from(row: &SqliteRow) -> StoreResult<UntrackedPr> {
    let dismissed: Option<&str> = row.try_get("dismissed_at")?;
    Ok(UntrackedPr {
        project_id: uuid_of(row.try_get("project_id")?)?,
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        url: row.try_get("url")?,
        title: row.try_get("title")?,
        author: row.try_get("author")?,
        is_bot: row.try_get("is_bot")?,
        head_ref: row.try_get("head_ref")?,
        base_ref: row.try_get("base_ref")?,
        head_sha: row.try_get("head_sha")?,
        trouble: serde_json::from_str(row.try_get("trouble")?)
            .map_err(|e| StoreError::Corrupt(format!("trouble: {e}")))?,
        first_seen_at: ts::dec(row.try_get("first_seen_at")?)?,
        last_seen_at: ts::dec(row.try_get("last_seen_at")?)?,
        dismissed_at: dismissed.map(ts::dec).transpose()?,
        adopted_task: opt_uuid(row, "adopted_task")?,
    })
}

/// Whether a task holds the PR (by URL, or by repo and number).
async fn held(
    conn: &mut SqliteConnection,
    in_scope: &str,
    repo: &str,
    number: i64,
    url: &str,
) -> StoreResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_prs WHERE scope_id = ?1 AND (url = ?2 OR (repo = ?3
         AND number = ?4))",
    )
    .bind(in_scope)
    .bind(url)
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

impl SqliteStore {
    pub(super) async fn upsert_untracked_pr(
        &self,
        s: &UntrackedSeen,
    ) -> StoreResult<Option<UntrackedPr>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        if held(&mut tx, in_scope, &s.repo, s.number, &s.url).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        let row = sqlx::query(concat!(
            "INSERT INTO untracked_prs
                 (scope_id, project_id, repo, number, url, title, author, is_bot, head_ref,
                  base_ref, head_sha, trouble, first_seen_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
             ON CONFLICT (scope_id, repo, number) DO UPDATE SET
                 project_id = excluded.project_id, url = excluded.url, title = excluded.title,
                 author = excluded.author, is_bot = excluded.is_bot,
                 head_ref = excluded.head_ref, base_ref = excluded.base_ref,
                 dismissed_at = CASE WHEN untracked_prs.head_sha = excluded.head_sha
                                     THEN untracked_prs.dismissed_at END,
                 head_sha = excluded.head_sha, trouble = excluded.trouble,
                 last_seen_at = excluded.last_seen_at
             RETURNING ",
            untracked_cols!()
        ))
        .bind(self.db.scope())
        .bind(s.project_id.to_string())
        .bind(&s.repo)
        .bind(s.number)
        .bind(&s.url)
        .bind(cap_chars(&s.title, PR_TITLE_MAX))
        .bind(&s.author)
        .bind(s.is_bot)
        .bind(&s.head_ref)
        .bind(&s.base_ref)
        .bind(&s.head_sha)
        .bind(serde_json::to_string(&s.trouble).expect("strings serialize"))
        .bind(ts::enc(s.now))
        .fetch_one(&mut *tx)
        .await?;
        let out = untracked_from(&row)?;
        tx.commit().await?;
        Ok(Some(out))
    }

    pub(super) async fn untracked_prs(&self, project: ProjectId) -> StoreResult<Vec<UntrackedPr>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            untracked_cols!(),
            " FROM untracked_prs
              WHERE scope_id = ?1 AND project_id = ?2 AND dismissed_at IS NULL
                AND adopted_task IS NULL
              ORDER BY repo, number"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(untracked_from)
        .collect()
    }

    pub(super) async fn dismiss_untracked_pr(
        &self,
        repo: &str,
        number: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE untracked_prs SET dismissed_at = ?4
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND dismissed_at IS NULL
                AND adopted_task IS NULL",
        )
        .bind(in_scope)
        .bind(repo)
        .bind(number)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn adopt_untracked_pr(&self, req: &AdoptRequest) -> StoreResult<Option<Task>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            untracked_cols!(),
            " FROM untracked_prs
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND adopted_task IS NULL"
        ))
        .bind(in_scope)
        .bind(&req.repo)
        .bind(req.number)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(untracked_from)
        .transpose()?;
        let Some(pr) = row.filter(|p| p.project_id == req.task.project_id) else {
            tx.rollback().await?;
            return Ok(None);
        };
        if held(&mut tx, in_scope, &pr.repo, pr.number, &pr.url).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        // Project and creator ids resolve through merges, as for `insert_task`.
        let task = Task {
            delivery_stage: Some(DeliveryStage::InPr),
            ..live_task(&mut tx, in_scope, &req.task).await?
        };
        write_task_rows(
            &mut tx,
            in_scope,
            &task,
            &[],
            req.token,
            &req.event,
            &req.first_message,
        )
        .await?;
        sqlx::query(
            "INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url, linked_by,
                                   linked_at,
                                   head_ref, base_ref, head_sha, title, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'open')",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .bind(task.project_id.to_string())
        .bind(&pr.repo)
        .bind(pr.number)
        .bind(&pr.url)
        .bind(PrLinkedBy::Adopted.as_str())
        .bind(ts::enc(req.now))
        .bind(&pr.head_ref)
        .bind(&pr.base_ref)
        .bind(&pr.head_sha)
        .bind(&pr.title)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO task_stages (scope_id, task_id, stage, reached_at) VALUES (?1,
                    ?2, ?3, ?4)",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .bind(DeliveryStage::InPr.as_str())
        .bind(ts::enc(req.now))
        .execute(&mut *tx)
        .await?;
        let at = req.now;
        super::task_spans::stage_reached(&mut tx, in_scope, task.id, "in_pr", at).await?;
        if !pr.head_sha.is_empty() {
            let head = (pr.repo.as_str(), pr.number, pr.head_sha.as_str());
            super::task_spans::observe_push(&mut tx, in_scope, task.id, head, at).await?;
        }
        let linked = pr_linked_event(task.id, &pr.url, req.event.actor, req.now);
        insert_event(&mut tx, in_scope, &linked, req.token).await?;
        sqlx::query(
            "UPDATE untracked_prs SET adopted_task = ?2 WHERE scope_id = ?1 AND repo = ?3
                     AND number = ?4",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .bind(&pr.repo)
        .bind(pr.number)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(in_scope)
        .bind(task.id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let adopted = task_from(&row)?;
        tx.commit().await?;
        Ok(Some(adopted))
    }
}
