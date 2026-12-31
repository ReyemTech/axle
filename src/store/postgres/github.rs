//! Delivery's GitHub source: ETags, the in-flight set, PR snapshots, CI, reviews and health.

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{
    CiState, GithubHealth, HealthState, Message, ProjectId, ReviewFinding, ReviewMarks, Task,
    TaskEvent, TaskId, TaskPr, merge_commits,
};
use crate::store::{
    CiWrite, CiWritten, FINDING_TEXT_MAX, InFlight, PR_TITLE_MAX, PendingPrMerge, PrSnapshot,
    ReviewMark, ReviewMarkWrite, ReviewWrite, StoreResult, cap_chars, ci_changed_event, late_link,
};

use super::PostgresStore;
use super::common::{
    begin, delivery_from, insert_event, insert_message, parse_text, pr_from, prs_of, task_from,
    task_lock, task_locked,
};
use super::process_metrics::{observe_ci, observe_reviews};
use crate::store::{LinkedRepoRow, followed_pairs, own_stages_max, stages_from_json};

impl PostgresStore {
    pub(super) async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT etag FROM github_cache WHERE key = $1")
                .bind(key)
                .fetch_optional(&mut *self.db.read().await?)
                .await?,
        )
    }

    pub(super) async fn put_etag(
        &self,
        key: &str,
        etag: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "INSERT INTO github_cache (key, etag, fetched_at) VALUES ($1, $2, $3)
             ON CONFLICT (scope_id, key) DO UPDATE SET etag = excluded.etag,
                                             fetched_at = excluded.fetched_at",
        )
        .bind(key)
        .bind(etag)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn pending_pr_merge(
        &self,
        task: TaskId,
    ) -> StoreResult<Option<PendingPrMerge>> {
        let row = sqlx::query(
            "SELECT pr_url, uuid, head_sha, method FROM pending_pr_merges WHERE task_id = $1",
        )
        .bind(task.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|row| {
            Ok(PendingPrMerge {
                pr_url: row.try_get("pr_url")?,
                uuid: row.try_get("uuid")?,
                head_sha: row.try_get("head_sha")?,
                method: parse_text(row.try_get("method")?)?,
            })
        })
        .transpose()
    }

    pub(super) async fn pending_pr_merge_tasks(&self) -> StoreResult<Vec<TaskId>> {
        let rows = sqlx::query("SELECT task_id FROM pending_pr_merges ORDER BY task_id")
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter()
            .map(|row| Ok(row.try_get::<Uuid, _>("task_id")?.into()))
            .collect()
    }

    pub(super) async fn start_pr_merge(
        &self,
        task: TaskId,
        pending: &PendingPrMerge,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let inserted = sqlx::query(
            "INSERT INTO pending_pr_merges (task_id, pr_url, uuid, head_sha, method)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (task_id) DO NOTHING",
        )
        .bind(task.as_uuid())
        .bind(&pending.pr_url)
        .bind(&pending.uuid)
        .bind(&pending.head_sha)
        .bind(pending.method.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(inserted != 0)
    }

    pub(super) async fn finish_pr_merge(
        &self,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        if let Some(uuid) = pending_uuid {
            let removed =
                sqlx::query("DELETE FROM pending_pr_merges WHERE task_id = $1 AND uuid = $2")
                    .bind(event.task_id.as_uuid())
                    .bind(uuid)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            if removed == 0 {
                return Ok(false);
            }
        }
        insert_event(&mut tx, event, None).await?;
        if let Some(note) = note {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        let mut out = self.delivery_rows(None).await?;
        out.extend(self.late_link_rows().await?);
        out.sort_by_key(|f| (f.waiting_since, f.task.id, f.pr.position));
        Ok(out)
    }

    /// The in-flight rows of `done` tasks: each late link (`late_link`) of a task whose
    /// stage is before its project's last enabled stage.
    async fn late_link_rows(&self) -> StoreResult<Vec<InFlight>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    t.done_at AS done_cutoff,
                    (SELECT s.stage FROM task_stages s WHERE s.task_id = t.id
                      ORDER BY CASE s.stage WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                        WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END DESC
                      LIMIT 1) AS own_stage,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.task_id = t.id)
                        AS waiting_since,
                    (SELECT s.detail->>'sha' FROM task_stages s
                      WHERE s.task_id = t.id AND s.stage = 'merged') AS merged_sha
               FROM tasks t
               JOIN task_prs p ON p.task_id = t.id
               JOIN project_delivery d ON d.project_id = t.project_id
              WHERE t.status = 'done' AND t.done_at IS NOT NULL
                AND p.number IS NOT NULL AND p.state <> 'closed' AND p.linked_at > t.done_at
                AND d.stages <> '[]'::jsonb AND d.github_enabled AND d.repo IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let ids: Vec<TaskId> = rows
            .iter()
            .map(|row| row.try_get::<Uuid, _>("id").map(Into::into))
            .collect::<Result<_, _>>()?;
        let tasks = self.get_tasks(&ids).await?;
        let prs = self.task_prs(&ids).await?;
        let project_ids: Vec<Uuid> = tasks.iter().map(|task| task.project_id.as_uuid()).collect();
        let mut conn = self.db.read().await?;
        let deliveries = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE project_id = ANY($1)"
        ))
        .bind(&project_ids)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(delivery_from)
        .collect::<StoreResult<Vec<_>>>()?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = row.try_get::<Uuid, _>("id")?.into();
            let url: &str = row.try_get("url")?;
            let waiting: Option<OffsetDateTime> = row.try_get("waiting_since")?;
            let merged_sha: Option<String> = row.try_get("merged_sha")?;
            let (Some(mut task), Some(pr)) = (
                tasks.iter().find(|task| task.id == id).cloned(),
                prs.iter()
                    .find(|pr| pr.task_id == id && pr.url == url)
                    .cloned(),
            ) else {
                continue;
            };
            let Some(delivery) = deliveries
                .iter()
                .find(|d| d.project_id == task.project_id)
                .cloned()
            else {
                continue;
            };
            let Some(last) = delivery.last_stage() else {
                continue;
            };
            // The task's own stage: a done parent's `delivery_stage` can be inherited from a
            // child in another project, past its own last stage with no PR of its own merged.
            let own_stage: Option<&str> = row.try_get("own_stage")?;
            let own = own_stage.map(parse_text).transpose()?;
            if !late_link(&task, &pr) || own.is_some_and(|s| s >= last) {
                continue;
            }
            // Delivery follows the late link from its own stage (`acting_stage`), so the row
            // carries that one as the task's stage.
            task.delivery_stage = own;
            out.push(InFlight {
                waiting_since: waiting.unwrap_or(task.updated_at),
                task,
                pr,
                delivery,
                merged_sha,
            });
        }
        Ok(out)
    }

    pub(super) async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, String)>> {
        // `delivery_rows` and `late_link_rows` decide per row; this reads the same rows (a
        // superset the rule then filters, `LinkedRepoRow::followed`) in one query.
        let rows = sqlx::query(
            "SELECT p.project_id AS project_id, p.repo AS repo, t.status AS status,
                    t.delivery_stage AS delivery_stage, t.updated_at AS updated_at,
                    d.stages::text AS stages,
                    (SELECT string_agg(s.stage, ',') FROM task_stages s
                      WHERE s.task_id = t.id) AS own_stages,
                    (t.status = 'done' AND t.done_at IS NOT NULL AND p.state <> 'closed'
                     AND p.linked_at > t.done_at) AS late
               FROM tasks t
               JOIN task_prs p ON p.task_id = t.id
               JOIN project_delivery d ON d.project_id = t.project_id
              WHERE t.status <> 'cancelled' AND p.number IS NOT NULL
                AND NOT (p.linked_at <= COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR NOT COALESCE(done.payload ? 'delivering', false)
                                      THEN done.created_at END
                       FROM task_events done
                      WHERE done.task_id = t.id AND done.kind IN ('done', 'delivered')
                      ORDER BY done.created_at DESC, done.id DESC LIMIT 1))
                    AND EXISTS (SELECT 1 FROM task_prs late
                      WHERE late.task_id = t.id AND late.number IS NOT NULL
                        AND late.state <> 'closed'
                        AND late.linked_at > COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR NOT COALESCE(done.payload ? 'delivering', false)
                                       THEN done.created_at END
                          FROM task_events done
                         WHERE done.task_id = t.id AND done.kind IN ('done', 'delivered')
                         ORDER BY done.created_at DESC, done.id DESC LIMIT 1))))
                AND d.stages <> '[]'::jsonb AND d.github_enabled AND d.repo IS NOT NULL
                AND (t.status <> 'done' OR t.updated_at >= $1
                     OR (p.state <> 'closed' AND p.linked_at > t.done_at))",
        )
        .bind(since)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(LinkedRepoRow {
                project_id: row.try_get::<Uuid, _>("project_id")?.into(),
                repo: row.try_get("repo")?,
                status: parse_text(row.try_get("status")?)?,
                stage: row
                    .try_get::<Option<&str>, _>("delivery_stage")?
                    .map(parse_text)
                    .transpose()?,
                own: own_stages_max(row.try_get("own_stages")?)?,
                updated_at: row.try_get("updated_at")?,
                late: row.try_get::<Option<bool>, _>("late")?.unwrap_or(false),
                stages: stages_from_json(row.try_get("stages")?)?,
            });
        }
        Ok(followed_pairs(out, since))
    }

    pub(super) async fn delivery_settled(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<InFlight>> {
        self.delivery_rows(Some(since)).await
    }

    /// In-flight tasks (`settled: None`), or recently done with an unfinished stage
    /// (`settled`). Completed tasks at their final stage are no longer linked.
    async fn delivery_rows(&self, settled: Option<OffsetDateTime>) -> StoreResult<Vec<InFlight>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    CASE WHEN t.status = 'delivering' THEN
                      (SELECT CASE WHEN done.kind = 'delivered' OR NOT COALESCE(done.payload ? 'delivering', false)
                         THEN done.created_at END FROM task_events done WHERE done.task_id = t.id
                         AND done.kind IN ('done', 'delivered') ORDER BY done.created_at DESC, done.id DESC LIMIT 1)
                      ELSE t.done_at END AS done_cutoff,
                    (SELECT s.stage FROM task_stages s WHERE s.task_id = t.id
                      ORDER BY CASE s.stage WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                        WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END DESC LIMIT 1) AS own_stage,
                    EXISTS (SELECT 1 FROM engine_sends e WHERE e.scope_id = t.scope_id AND e.task_id = t.id
                      AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage') AND e.state IN ('sending', 'failed')) AS unfinished_stage_send,
                    EXISTS (SELECT 1 FROM engine_marks am WHERE am.scope_id = t.scope_id
                      AND lower(am.repo_path) = lower(p.repo) AND am.number = p.number
                      AND am.rule = 'auto_merge_request' AND p.state = 'merged' AND p.merged_at IS NOT NULL
                      AND lower(am.head_sha) = lower(COALESCE(p.head_sha, ''))
                      AND am.detail->>'audited' IS DISTINCT FROM 'true') AS pending_auto_merge_audit,
                    EXISTS (SELECT 1 FROM engine_marks m
                      JOIN engine_marks o ON o.scope_id = axl_current_scope() AND o.forge = m.forge
                        AND o.host = m.host AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                        AND o.head_sha = 'stack_order'
                      JOIN tasks ot ON ot.scope_id = axl_current_scope() AND ot.id = (o.detail->>'task')::uuid
                      WHERE m.scope_id = t.scope_id AND lower(m.repo_path) = lower(p.repo) AND m.number = p.number
                        AND m.head_sha IN ('stack_order', 'stack_order_member') AND m.rule LIKE 'stack_order:%'
                        AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                          OR (m.head_sha = 'stack_order_member' AND o.number::text = m.detail->>'parent'))
                        AND o.detail->>'closed' IS DISTINCT FROM 'true'
                        AND (ot.status NOT IN ('done', 'cancelled') OR o.detail->>'closing' = 'true')) AS pending_stack_order,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.task_id = t.id)
                        AS waiting_since,
                    (SELECT s.detail->>'sha' FROM task_stages s
                      WHERE s.task_id = t.id AND s.stage = 'merged') AS merged_sha
               FROM tasks t
               JOIN task_prs p ON p.task_id = t.id
               JOIN project_delivery d ON d.project_id = t.project_id
              WHERE ((CASE WHEN $1::timestamptz IS NULL
                           THEN t.status NOT IN ('done', 'cancelled')
                           ELSE t.status <> 'cancelled' AND t.updated_at >= $1 END)
                     OR EXISTS (
                         SELECT 1 FROM engine_sends e
                          WHERE e.scope_id = t.scope_id AND e.task_id = t.id
                            AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                            AND e.state IN ('sending', 'failed'))
                     OR EXISTS (
                         SELECT 1 FROM engine_marks am
                          WHERE am.scope_id = t.scope_id AND lower(am.repo_path) = lower(p.repo)
                            AND am.number = p.number AND am.rule = 'auto_merge_request'
                            AND p.state = 'merged'
                            AND lower(am.head_sha) = lower(p.head_sha)
                            AND am.detail->>'audited' IS DISTINCT FROM 'true')
                     OR EXISTS (
                         SELECT 1 FROM engine_marks m
                         JOIN engine_marks o ON o.scope_id = axl_current_scope()
                           AND o.forge = m.forge AND o.host = m.host
                           AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                           AND o.head_sha = 'stack_order'
                         JOIN tasks ot ON ot.scope_id = axl_current_scope()
                           AND ot.id = (o.detail->>'task')::uuid
                          WHERE m.scope_id = t.scope_id AND lower(m.repo_path) = lower(p.repo)
                            AND m.number = p.number
                            AND m.head_sha IN ('stack_order', 'stack_order_member')
                            AND m.rule LIKE 'stack_order:%'
                            AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                              OR (m.head_sha = 'stack_order_member'
                                  AND o.number::text = m.detail->>'parent'))
                            AND o.detail->>'closed' IS DISTINCT FROM 'true'
                            AND (ot.status NOT IN ('done', 'cancelled')
                              OR o.detail->>'closing' = 'true')))
                AND p.number IS NOT NULL
                AND NOT (p.linked_at <= COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR NOT COALESCE(done.payload ? 'delivering', false)
                                      THEN done.created_at END
                       FROM task_events done
                      WHERE done.task_id = t.id AND done.kind IN ('done', 'delivered')
                      ORDER BY done.created_at DESC, done.id DESC LIMIT 1))
                    AND EXISTS (SELECT 1 FROM task_prs late
                      WHERE late.task_id = t.id
                        AND late.number IS NOT NULL AND late.state <> 'closed'
                        AND late.linked_at > COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR NOT COALESCE(done.payload ? 'delivering', false)
                                       THEN done.created_at END
                          FROM task_events done
                         WHERE done.task_id = t.id AND done.kind IN ('done', 'delivered')
                         ORDER BY done.created_at DESC, done.id DESC LIMIT 1))))
                AND d.stages <> '[]'::jsonb AND d.github_enabled AND d.repo IS NOT NULL",
        )
        .bind(settled)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let ids: Vec<TaskId> = rows
            .iter()
            .map(|row| row.try_get::<Uuid, _>("id").map(Into::into))
            .collect::<Result<_, _>>()?;
        let tasks = self.get_tasks(&ids).await?;
        let prs = self.task_prs(&ids).await?;
        let project_ids: Vec<Uuid> = tasks.iter().map(|task| task.project_id.as_uuid()).collect();
        let mut conn = self.db.read().await?;
        let deliveries = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE project_id = ANY($1)"
        ))
        .bind(&project_ids)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(delivery_from)
        .collect::<StoreResult<Vec<_>>>()?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = row.try_get::<Uuid, _>("id")?.into();
            let url: &str = row.try_get("url")?;
            let waiting: Option<OffsetDateTime> = row.try_get("waiting_since")?;
            let merged_sha: Option<String> = row.try_get("merged_sha")?;
            let (Some(mut task), Some(pr)) = (
                tasks.iter().find(|task| task.id == id).cloned(),
                prs.iter()
                    .find(|pr| pr.task_id == id && pr.url == url)
                    .cloned(),
            ) else {
                continue;
            };
            let Some(delivery) = deliveries
                .iter()
                .find(|d| d.project_id == task.project_id)
                .cloned()
            else {
                continue;
            };
            let Some(last) = delivery.last_stage() else {
                continue;
            };
            let unfinished_stage_send: bool = row.try_get("unfinished_stage_send")?;
            let pending_stack_order: bool = row.try_get("pending_stack_order")?;
            let pending_auto_merge_audit: bool = row.try_get("pending_auto_merge_audit")?;
            if pr.state == crate::domain::PrState::Closed
                && pr.merged_at.is_none()
                && !pending_stack_order
            {
                continue;
            }
            let at_last = task.delivery_stage.is_some_and(|s| s >= last);
            let active_task = !matches!(
                task.status,
                crate::domain::TaskStatus::Done | crate::domain::TaskStatus::Cancelled
            );
            let keep = unfinished_stage_send
                || pending_stack_order
                || pending_auto_merge_audit
                || (settled.is_none() && active_task)
                || (!at_last
                    && (settled.is_none() || task.status == crate::domain::TaskStatus::Done));
            if !keep {
                continue;
            }
            let cutoff: Option<OffsetDateTime> = row.try_get("done_cutoff")?;
            if cutoff.is_some_and(|done| pr.number.is_some() && pr.linked_at > done) {
                let own_stage: Option<&str> = row.try_get("own_stage")?;
                task.delivery_stage = own_stage.map(parse_text).transpose()?;
            }
            out.push(InFlight {
                waiting_since: waiting.unwrap_or(task.updated_at),
                task,
                pr,
                delivery,
                merged_sha,
            });
        }
        out.sort_by_key(|f| (f.waiting_since, f.task.id, f.pr.position));
        Ok(out)
    }

    pub(super) async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE status NOT IN ('done', 'cancelled')
               AND EXISTS (SELECT 1 FROM project_delivery d
                            WHERE d.project_id = tasks.project_id AND d.stages <> '[]'::jsonb
                              AND d.github_enabled AND d.repo = $1)
             ORDER BY created_at, id"
        ))
        .bind(repo)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn linked_pr_numbers(
        &self,
        repo: &str,
        numbers: &[i64],
    ) -> StoreResult<Vec<i64>> {
        if numbers.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT number FROM task_prs WHERE repo = $1 AND number = ANY($2)",
        )
        .bind(repo)
        .bind(numbers)
        .fetch_all(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): the row read here is the one a link or unlink
        // replaces under the same lock.
        task_lock(&mut tx).await?;
        let task: Option<Uuid> =
            sqlx::query_scalar("SELECT task_id FROM task_prs WHERE repo = $1 AND number = $2")
                .bind(&s.repo)
                .bind(s.number)
                .fetch_optional(&mut *tx)
                .await?;
        let previous = match task {
            Some(t) if task_locked(&mut tx, t.into()).await?.is_some() => prs_of(&mut tx, t.into())
                .await?
                .into_iter()
                .find(|p| p.repo == s.repo && p.number == Some(s.number)),
            _ => None,
        };
        let Some(previous) = previous.filter(|p| p.number == Some(s.number)) else {
            tx.rollback().await?;
            return Ok(None);
        };
        // A new head is a push to the task holding the PR.
        if !s.head_sha.is_empty() && previous.head_sha.as_deref() != Some(s.head_sha.as_str()) {
            let pr = (s.repo.as_str(), s.number, s.head_sha.as_str());
            super::task_spans::observe_push(&mut tx, previous.task_id, pr, now).await?;
        }
        sqlx::query(
            "UPDATE task_prs
                SET ci_state = CASE WHEN head_sha IS DISTINCT FROM $2 THEN 'none' ELSE ci_state END,
                    ci_failing = CASE WHEN head_sha IS DISTINCT FROM $2 THEN '[]'::jsonb
                                      ELSE ci_failing END,
                    head_ref = $1, head_sha = $2, base_ref = $3, title = $4, state = $5,
                    merged_at = $6, merge_commit_sha = $7, mergeable = COALESCE($8, mergeable),
                    checked_at = $9, default_branch = COALESCE($12, default_branch),
                    closed_at = CASE WHEN $5 = 'open' THEN NULL
                                     ELSE COALESCE(closed_at, $6, $9) END
              WHERE repo = $10 AND number = $11",
        )
        .bind(&s.head_ref)
        .bind(&s.head_sha)
        .bind(&s.base_ref)
        .bind(cap_chars(&s.title, PR_TITLE_MAX))
        .bind(s.state.as_str())
        .bind(s.merged_at)
        .bind(&s.merge_commit_sha)
        .bind(&s.mergeable)
        .bind(now)
        .bind(&s.repo)
        .bind(s.number)
        .bind(s.default_branch.as_deref().map(|b| cap_chars(b, 255)))
        .execute(&mut *tx)
        .await?;
        // The PR's opening time moves the task's first push (`task_flow.first_push_at`).
        if let Some(opened) = s.opened_at {
            let task: Option<Uuid> = sqlx::query_scalar(
                "UPDATE task_prs SET opened_at = $3
                  WHERE repo = $1 AND number = $2 AND opened_at IS DISTINCT FROM $3
                  RETURNING task_id",
            )
            .bind(&s.repo)
            .bind(s.number)
            .bind(opened)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(task) = task {
                super::task_flow::refresh_task_flow(&mut tx, task.into()).await?;
            }
        }
        tx.commit().await?;
        Ok(Some(previous))
    }

    pub(super) async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        // The task's PR, named by repo and number, still at this head (CI is read per head
        // SHA; two PRs of one task can share a head).
        let pr = match task_locked(&mut tx, w.task).await? {
            Some(_) => prs_of(&mut tx, w.task).await?.into_iter().find(|p| {
                p.repo == w.repo
                    && p.number == Some(w.number)
                    && p.head_sha.as_deref() == Some(w.head_sha.as_str())
            }),
            None => None,
        };
        let Some(pr) = pr else {
            tx.rollback().await?;
            return Ok(None);
        };
        // Record the first actual poll even when it matches a pre-existing PR snapshot.
        observe_ci(&mut tx, w).await?;
        let previous = pr.ci_state;
        if previous == w.state && pr.ci_failing == w.failing {
            tx.commit().await?;
            return Ok(Some(CiWritten {
                previous,
                changed: false,
                noted: false,
            }));
        }
        sqlx::query(
            "UPDATE task_prs SET ci_state = $1, ci_failing = $2::jsonb, checked_at = $3,
                    ci_failing_since = CASE $1 WHEN 'failing' THEN COALESCE(ci_failing_since, $3)
                                               WHEN 'passing' THEN NULL
                                               ELSE ci_failing_since END
              WHERE task_id = $4 AND url = $5",
        )
        .bind(w.state.as_str())
        .bind(serde_json::to_string(&w.failing).expect("strings serialize"))
        .bind(w.now)
        .bind(w.task.as_uuid())
        .bind(&pr.url)
        .execute(&mut *tx)
        .await?;
        let changed = previous != w.state;
        if changed {
            let pr = (w.repo.as_str(), w.number, w.head_sha.as_str());
            super::task_spans::observe_ci(&mut tx, w.task, pr, w.state.as_str(), w.now).await?;
        }
        let mut noted = false;
        if changed {
            if w.state == CiState::Failing
                && let Some(note) = &w.note
            {
                let sent: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM task_events
                      WHERE task_id = $1 AND kind = 'ci_changed'
                        AND payload->>'state' = 'failing' AND payload->>'head_sha' = $2",
                )
                .bind(w.task.as_uuid())
                .bind(&w.head_sha)
                .fetch_one(&mut *tx)
                .await?;
                if sent == 0 {
                    insert_message(&mut tx, note, None).await?;
                    noted = true;
                }
            }
            insert_event(&mut tx, &ci_changed_event(w, pr.number), None).await?;
        }
        tx.commit().await?;
        Ok(Some(CiWritten {
            previous,
            changed,
            noted,
        }))
    }

    pub(super) async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        if task_locked(&mut tx, w.task).await?.is_none() {
            tx.rollback().await?;
            return Ok(false);
        }
        let linked: Option<(String, String, String)> = sqlx::query_as(
            "SELECT repo, codex_commits, codex_clean_commits FROM task_prs WHERE task_id = $1 AND number = $2 AND repo = $3",
        )
        .bind(w.task.as_uuid())
        .bind(w.number)
        .bind(&w.repo)
.fetch_optional(&mut *tx)
        .await?;
        let Some((repo, codex, clean)) = linked.filter(|(r, _, _)| *r == w.repo) else {
            tx.rollback().await?;
            return Ok(false);
        };
        let known = ReviewMarks::parse_codex(&codex);
        let merged = merge_commits(&known, &w.codex_commits);
        let known_clean = ReviewMarks::parse_codex(&clean);
        let merged_clean = crate::domain::merge_clean_commits(
            &known_clean,
            &w.codex_commits,
            &w.codex_clean_commits,
        );
        // Requests reserve a round before posting it, and can be rolled back. The
        // metrics count reviewed heads confirmed by this poll.
        if merged.len() > known.len() {
            observe_reviews(&mut tx, w, &merged[known.len()..]).await?;
        }
        let (lower, base) = crate::store::recount_base(w, &known);
        let mut moved = 0;
        if merged != known || merged_clean != known_clean {
            moved += sqlx::query(
                "UPDATE task_prs SET codex_commits = $1, codex_clean_commits = $6
                  WHERE task_id = $2 AND number = $3 AND repo = $5
                    AND codex_commits = $4 AND codex_clean_commits = $7",
            )
            .bind(merged.join(" "))
            .bind(w.task.as_uuid())
            .bind(w.number)
            .bind(&codex)
            .bind(&w.repo)
            .bind(merged_clean.join(" "))
            .bind(&clean)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        moved += sqlx::query(
            "UPDATE task_prs
                SET review_state = $1,
                    review_comment_cursor = GREATEST(review_comment_cursor, $2),
                    review_cursor = GREATEST(review_cursor, $3),
                    review_rounds = CASE
                        WHEN $9 AND review_rounds = $10
                             AND review_requested_head IS NOT DISTINCT FROM $11::text THEN $6
                        ELSE GREATEST(review_rounds, $6) END,
                    review_next_counted = COALESCE($8::boolean, review_next_counted)
              WHERE task_id = $4 AND number = $5 AND repo = $7
                AND (review_state <> $1 OR review_comment_cursor < $2 OR review_cursor < $3
                     OR review_rounds < $6
                     OR ($9 AND review_rounds = $10
                         AND review_requested_head IS NOT DISTINCT FROM $11::text
                         AND review_rounds <> $6)
                     OR ($8::boolean IS NOT NULL AND review_next_counted IS DISTINCT FROM $8))",
        )
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(w.task.as_uuid())
        .bind(w.number)
        .bind(w.rounds.unwrap_or(0))
        .bind(&w.repo)
        .bind(w.next_counted)
        .bind(lower)
        .bind(base.map(|b| b.rounds))
        .bind(base.and_then(|b| b.requested_head.as_deref()))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        for f in &w.findings {
            moved += sqlx::query(
                "INSERT INTO review_findings
                    (task_id, repo, number, comment_id, severity, author, title, path, line,
                     url, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
                 ON CONFLICT (task_id, comment_id) DO NOTHING",
            )
            .bind(w.task.as_uuid())
            .bind(&repo)
            .bind(w.number)
            .bind(f.comment_id)
            .bind(f.severity.as_str())
            .bind(cap_chars(&f.author, FINDING_TEXT_MAX))
            .bind(cap_chars(&f.title, FINDING_TEXT_MAX))
            .bind(f.path.as_deref().map(|p| cap_chars(p, FINDING_TEXT_MAX)))
            .bind(f.line)
            .bind(f.url.as_deref())
            .bind(w.now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        for (comment, state) in &w.settled {
            moved += sqlx::query(
                "UPDATE review_findings SET state = $1, updated_at = $2
                  WHERE task_id = $3 AND comment_id = $4 AND state = 'open' AND state <> $1",
            )
            .bind(state.as_str())
            .bind(w.now)
            .bind(w.task.as_uuid())
            .bind(comment)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        if moved == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let pr = (w.repo.as_str(), w.number);
        super::task_spans::reviews_seen(&mut tx, w.task, pr, &w.codex_commits, w.now).await?;
        if let Some(note) = &w.note {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // A request writes a review-round span, whose foreign key locks the task row: take
        // the task lock and row first, in the order the PR polls take them.
        if matches!(
            w.mark,
            ReviewMark::Request { .. }
                | ReviewMark::Rerequested { .. }
                | ReviewMark::Unrequest { .. }
        ) {
            task_lock(&mut tx).await?;
            if task_locked(&mut tx, w.task).await?.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
        }
        let task = w.task.as_uuid();
        let done = match &w.mark {
            ReviewMark::Request { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = $3,
                            review_rounds = GREATEST(review_rounds, $4)
                      WHERE task_id = $1 AND number = $2 AND repo = $5 AND state = 'open' AND head_sha = $3
                        AND review_requested_head IS DISTINCT FROM $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Rerequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = $3,
                            review_rounds = GREATEST(review_rounds, $4)
                      WHERE task_id = $1 AND number = $2 AND repo = $5 AND state = 'open' AND head_sha = $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Rerequested { head, .. } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = review_requested_head
                      WHERE task_id = $1 AND number = $2 AND repo = $4 AND state = 'open'
                        AND head_sha = $3 AND review_requested_head = $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Unrequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = NULL, review_rounds = $4
                      WHERE task_id = $1 AND number = $2 AND repo = $5 AND review_requested_head = $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Wanted { head } => {
                sqlx::query(
                    "UPDATE task_prs SET review_wanted_head = $3
                      WHERE task_id = $1 AND number = $2 AND repo = $4 AND state = 'open' AND head_sha = $3
                        AND review_wanted_head IS DISTINCT FROM $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapReached => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_reached = true
                      WHERE task_id = $1 AND number = $2 AND repo = $3 AND NOT review_cap_reached",
                )
                .bind(task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapNoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = true
                      WHERE task_id = $1 AND number = $2 AND repo = $3 AND NOT review_cap_noted",
                )
                .bind(task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapUnnoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = false
                      WHERE task_id = $1 AND number = $2 AND repo = $3 AND review_cap_noted",
                )
                .bind(task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Diff { head, hash } => {
                sqlx::query(
                    "UPDATE task_prs SET review_diff_head = $3, review_diff_hash = $4
                      WHERE task_id = $1 AND number = $2 AND repo = $5 AND state = 'open' AND head_sha = $3
                        AND (review_diff_head IS DISTINCT FROM $3
                             OR review_diff_hash IS DISTINCT FROM $4)",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(hash)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
        }
        .rows_affected();
        if done != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        match &w.mark {
            ReviewMark::Request { head, rounds } | ReviewMark::Rerequested { head, rounds } => {
                let pr = (w.repo.as_str(), w.number, head.as_str());
                super::task_spans::review_requested(&mut tx, w.task, pr, *rounds, w.at).await?;
            }
            ReviewMark::Unrequest { head, .. } => {
                let pr = (w.repo.as_str(), w.number, head.as_str());
                super::task_spans::review_unrequested(&mut tx, w.task, pr, w.at).await?;
            }
            _ => {}
        }
        if let Some(note) = &w.note {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn review_findings(&self, task: TaskId) -> StoreResult<Vec<ReviewFinding>> {
        sqlx::query(
            "SELECT f.task_id, f.repo, f.number, f.comment_id, f.severity, f.state, f.author,
                    f.title, f.path, f.line, f.url, f.created_at, f.updated_at
               FROM review_findings f
               JOIN task_prs p ON p.task_id = f.task_id AND p.repo = f.repo
                              AND p.number = f.number
              WHERE f.task_id = $1
              ORDER BY f.comment_id",
        )
        .bind(task.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(ReviewFinding {
                task_id: row.try_get::<Uuid, _>("task_id")?.into(),
                repo: row.try_get("repo")?,
                number: row.try_get("number")?,
                comment_id: row.try_get("comment_id")?,
                severity: parse_text(row.try_get("severity")?)?,
                state: parse_text(row.try_get("state")?)?,
                author: row.try_get("author")?,
                title: row.try_get("title")?,
                path: row.try_get("path")?,
                line: row.try_get("line")?,
                url: row.try_get("url")?,
                created_at: row.try_get("created_at")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .collect()
    }

    pub(super) async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs
             WHERE number IS NOT NULL AND state = 'open' AND review_rounds > 0
               AND EXISTS (SELECT 1 FROM tasks t WHERE t.id = task_prs.task_id
                             AND t.status NOT IN ('done', 'cancelled'))
             ORDER BY task_id"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(pr_from)
        .collect()
    }

    pub(super) async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT state FROM github_health WHERE scope = $1 FOR UPDATE")
                .bind(scope)
                .fetch_optional(&mut *tx)
                .await?;
        let ok = state == HealthState::Ok;
        let changed = match current.as_deref() {
            Some(c) => c != state.as_str(),
            None => !ok,
        };
        sqlx::query(
            "INSERT INTO github_health (scope, state, since, until, last_ok_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (scope_id, scope) DO UPDATE
                SET since = CASE WHEN github_health.state = excluded.state
                                 THEN github_health.since ELSE excluded.since END,
                    state = excluded.state,
                    until = excluded.until,
                    last_ok_at = COALESCE(excluded.last_ok_at, github_health.last_ok_at)",
        )
        .bind(scope)
        .bind(state.as_str())
        .bind(now)
        .bind(until)
        .bind(ok.then_some(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        sqlx::query(
            "SELECT scope, state, since, until, last_ok_at, token_expires_at, token_expires_label
               FROM github_health ORDER BY scope",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(GithubHealth {
                scope: row.try_get("scope")?,
                state: parse_text(row.try_get("state")?)?,
                since: row.try_get("since")?,
                until: row.try_get("until")?,
                last_ok_at: row.try_get("last_ok_at")?,
                token_expires_at: row.try_get("token_expires_at")?,
                token_expires_label: row.try_get("token_expires_label")?,
            })
        })
        .collect()
    }

    pub(super) async fn set_github_token_expiry(
        &self,
        expiry: Option<(OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let found = sqlx::query(
            "UPDATE github_health SET token_expires_at = $1, token_expires_label = $2
              WHERE scope = 'token'",
        )
        .bind(expiry.map(|e| e.0))
        .bind(expiry.map(|e| e.1))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(found)
    }

    pub(super) async fn set_pr_stack_parent(
        &self,
        url: &str,
        task: TaskId,
        number: i64,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET stacked_on_task = $2, stacked_on_number = $3
              WHERE url = $1 AND (stacked_on_task IS DISTINCT FROM $2
                                  OR stacked_on_number IS DISTINCT FROM $3)",
        )
        .bind(url)
        .bind(task.as_uuid())
        .bind(number)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn set_pr_queue(
        &self,
        w: &crate::store::PrQueueWrite,
    ) -> StoreResult<Option<bool>> {
        let mut tx = begin(&self.db).await?;
        let row = sqlx::query(
            "SELECT url, head_sha, merge_queue_state, merge_queue_position, merge_queue_head,
                    merge_queue_at
               FROM task_prs WHERE task_id = $1 AND repo = $2 AND number = $3 FOR UPDATE",
        )
        .bind(w.task.as_uuid())
        .bind(&w.repo)
        .bind(w.number)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let head: Option<String> = row.try_get("head_sha")?;
        let at: Option<OffsetDateTime> = row.try_get("merge_queue_at")?;
        if head.as_deref() != Some(w.head_sha.as_str()) || at.is_some_and(|at| at > w.observed_at) {
            tx.rollback().await?;
            return Ok(None);
        }
        let before = crate::store::pr_queue_of(
            row.try_get("merge_queue_state")?,
            row.try_get("merge_queue_position")?,
            row.try_get::<Option<String>, _>("merge_queue_head")?
                .as_deref(),
            head.as_deref(),
        );
        let url: String = row.try_get("url")?;
        sqlx::query(
            "UPDATE task_prs SET merge_queue_state = $2, merge_queue_position = $3,
                    merge_queue_head = $4, merge_queue_at = $5
              WHERE task_id = $1 AND url = $6",
        )
        .bind(w.task.as_uuid())
        .bind(w.queue.as_ref().map(|q| q.state.as_str()))
        .bind(w.queue.as_ref().map(|q| q.position))
        .bind(&w.head_sha)
        .bind(w.observed_at)
        .bind(&url)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(before != w.queue))
    }

    pub(super) async fn prs_by_branch(
        &self,
        repo: &str,
        branch: &str,
        side: crate::store::BranchSide,
    ) -> StoreResult<Vec<TaskPr>> {
        let sql = match side {
            crate::store::BranchSide::Head => concat!(
                "SELECT ",
                pr_cols!(),
                " FROM task_prs WHERE repo = $1 AND head_ref = $2 ORDER BY linked_at, url"
            ),
            crate::store::BranchSide::Base => concat!(
                "SELECT ",
                pr_cols!(),
                " FROM task_prs WHERE repo = $1 AND base_ref = $2 ORDER BY linked_at, url"
            ),
        };
        sqlx::query(sql)
            .bind(repo)
            .bind(branch)
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(pr_from)
            .collect()
    }

    pub(super) async fn prs_by_heads(
        &self,
        heads: &[(String, String)],
    ) -> StoreResult<Vec<TaskPr>> {
        if heads.is_empty() {
            return Ok(Vec::new());
        }
        let (repos, branches): (Vec<&str>, Vec<&str>) =
            heads.iter().map(|(r, b)| (r.as_str(), b.as_str())).unzip();
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE (repo, head_ref) IN (
                SELECT * FROM UNNEST($1::text[], $2::text[]))
              ORDER BY linked_at, url"
        ))
        .bind(repos)
        .bind(branches)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(pr_from)
        .collect()
    }

    pub(super) async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET stacked_on_task = NULL, stacked_on_number = NULL
              WHERE url = $1 AND (stacked_on_task IS NOT NULL OR stacked_on_number IS NOT NULL)",
        )
        .bind(url)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET restack_sha = $2
              WHERE url = $1 AND restack_sha IS DISTINCT FROM $2",
        )
        .bind(url)
        .bind(parent_sha)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}
