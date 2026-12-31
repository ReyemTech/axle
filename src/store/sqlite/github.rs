//! Delivery's GitHub source: ETags, the in-flight set, PR snapshots, CI, reviews and health.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{
    CiState, GithubHealth, HealthState, Message, ProjectDelivery, ProjectId, ReviewFinding,
    ReviewMarks, Task, TaskEvent, TaskId, TaskPr, merge_commits,
};
use crate::store::{
    CiWrite, CiWritten, FINDING_TEXT_MAX, InFlight, PR_TITLE_MAX, PendingPrMerge, PrSnapshot,
    ReviewMark, ReviewMarkWrite, ReviewWrite, StoreResult, cap_chars, ci_changed_event, late_link,
};

use super::SqliteStore;
use super::common::{
    delivery_from, insert_event, insert_message, parse_text, pr_from, prs_of, task_from,
    task_locked, ts, uuid_of,
};
use super::process_metrics::{observe_ci, observe_reviews};
use crate::store::{LinkedRepoRow, followed_pairs, own_stages_max, stages_from_json};

impl SqliteStore {
    pub(super) async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        let in_scope = self.db.scope();
        Ok(
            sqlx::query_scalar("SELECT etag FROM github_cache WHERE scope_id = ?1 AND key = ?2")
                .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO github_cache (scope_id, key, etag, fetched_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (scope_id, key) DO UPDATE SET etag = excluded.etag,
                                             fetched_at = excluded.fetched_at",
        )
        .bind(in_scope)
        .bind(key)
        .bind(etag)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn pending_pr_merge(
        &self,
        task: TaskId,
    ) -> StoreResult<Option<PendingPrMerge>> {
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT pr_url, uuid, head_sha, method FROM pending_pr_merges WHERE scope_id = ?1
             AND task_id = ?2",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT task_id FROM pending_pr_merges WHERE scope_id = ?1 ORDER BY task_id",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| uuid_of(row.try_get("task_id")?))
            .collect()
    }

    pub(super) async fn start_pr_merge(
        &self,
        task: TaskId,
        pending: &PendingPrMerge,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let inserted = sqlx::query(
            "INSERT INTO pending_pr_merges (scope_id, task_id, pr_url, uuid, head_sha, method)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (task_id) DO NOTHING",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        if let Some(uuid) = pending_uuid {
            let removed = sqlx::query(
                "DELETE FROM pending_pr_merges WHERE scope_id = ?1 AND task_id = ?2 AND uuid = ?3",
            )
            .bind(in_scope)
            .bind(event.task_id.to_string())
            .bind(uuid)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if removed == 0 {
                return Ok(false);
            }
        }
        insert_event(&mut tx, in_scope, event, None).await?;
        if let Some(note) = note {
            insert_message(&mut tx, in_scope, note, None).await?;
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
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        // Timestamps are stored fixed width (`ts::enc`), so text order is time order.
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    (SELECT group_concat(s.stage) FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id) AS own_stages,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.scope_id = ?1
                      AND s.task_id = t.id)
                        AS waiting_since,
                    (SELECT json_extract(s.detail, '$.sha') FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id AND s.stage = 'merged') AS
                        merged_sha
               FROM tasks t
               JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = t.id
               JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
              WHERE t.scope_id = ?1 AND t.status = 'done' AND t.done_at IS NOT NULL
                AND p.number IS NOT NULL AND p.state <> 'closed' AND p.linked_at > t.done_at
                AND d.stages <> '[]' AND d.github_enabled = 1 AND d.repo IS NOT NULL",
        )
        .bind(in_scope)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let (tasks, prs, deliveries) = self.in_flight_parts(&rows).await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = uuid_of(row.try_get("id")?)?;
            let url: &str = row.try_get("url")?;
            let waiting: Option<&str> = row.try_get("waiting_since")?;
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
            let own = own_stages_max(row.try_get("own_stages")?)?;
            if !late_link(&task, &pr) || own.is_some_and(|s| s >= last) {
                continue;
            }
            // Delivery follows the late link from its own stage (`acting_stage`), so the row
            // carries that one as the task's stage.
            task.delivery_stage = own;
            let waiting_since = waiting.map(ts::dec).transpose()?.unwrap_or(task.updated_at);
            out.push(InFlight {
                task,
                pr,
                delivery,
                waiting_since,
                merged_sha,
            });
        }
        Ok(out)
    }

    /// The tasks, their PRs and their projects' delivery settings for in-flight `rows` (an
    /// `id` column each), in three reads instead of three per row.
    async fn in_flight_parts(
        &self,
        rows: &[sqlx::sqlite::SqliteRow],
    ) -> StoreResult<(Vec<Task>, Vec<TaskPr>, Vec<ProjectDelivery>)> {
        let ids: Vec<TaskId> = rows
            .iter()
            .map(|row| uuid_of(row.try_get("id")?))
            .collect::<StoreResult<_>>()?;
        if ids.is_empty() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        let tasks = self.get_tasks(&ids).await?;
        let prs = self.task_prs(&ids).await?;
        let projects: Vec<String> = tasks.iter().map(|t| t.project_id.to_string()).collect();
        let deliveries = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery
             WHERE scope_id = ?1 AND project_id IN (SELECT value FROM json_each(?2))"
        ))
        .bind(self.db.scope())
        .bind(serde_json::to_string(&projects).expect("strings serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(delivery_from)
        .collect::<StoreResult<Vec<_>>>()?;
        Ok((tasks, prs, deliveries))
    }

    pub(super) async fn followed_pr_repos(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(ProjectId, String)>> {
        let in_scope = self.db.scope();
        // `delivery_rows` and `late_link_rows` decide per row; this reads the same rows (a
        // superset the rule then filters, `LinkedRepoRow::followed`) in one query.
        let rows = sqlx::query(
            "SELECT p.project_id AS project_id, p.repo AS repo, t.status AS status,
                    t.delivery_stage AS delivery_stage, t.updated_at AS updated_at,
                    d.stages AS stages,
                    (SELECT group_concat(s.stage) FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id) AS own_stages,
                    (t.status = 'done' AND t.done_at IS NOT NULL AND p.state <> 'closed'
                     AND p.linked_at > t.done_at) AS late
               FROM tasks t
               JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = t.id
               JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
              WHERE t.scope_id = ?1 AND t.status <> 'cancelled' AND p.number IS NOT NULL
                AND NOT (p.linked_at <= COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR json_extract(done.payload, '$.delivering') IS NULL
                                      THEN done.created_at END
                       FROM task_events done
                      WHERE done.scope_id = ?1 AND done.task_id = t.id
                        AND done.kind IN ('done', 'delivered')
                      ORDER BY done.created_at DESC, done.id DESC LIMIT 1))
                    AND EXISTS (SELECT 1 FROM task_prs late
                      WHERE late.scope_id = ?1 AND late.task_id = t.id
                        AND late.number IS NOT NULL AND late.state <> 'closed'
                        AND late.linked_at > COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR json_extract(done.payload, '$.delivering') IS NULL
                                       THEN done.created_at END
                          FROM task_events done
                         WHERE done.scope_id = ?1 AND done.task_id = t.id
                           AND done.kind IN ('done', 'delivered')
                         ORDER BY done.created_at DESC, done.id DESC LIMIT 1))))
                AND d.stages <> '[]' AND d.github_enabled = 1 AND d.repo IS NOT NULL
                AND (t.status <> 'done' OR t.updated_at >= ?2
                     OR (p.state <> 'closed' AND p.linked_at > t.done_at))",
        )
        .bind(in_scope)
        .bind(ts::enc(since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(LinkedRepoRow {
                project_id: uuid_of(row.try_get("project_id")?)?,
                repo: row.try_get("repo")?,
                status: parse_text(row.try_get("status")?)?,
                stage: row
                    .try_get::<Option<&str>, _>("delivery_stage")?
                    .map(parse_text)
                    .transpose()?,
                own: own_stages_max(row.try_get("own_stages")?)?,
                updated_at: ts::dec(row.try_get("updated_at")?)?,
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
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    CASE WHEN t.status = 'delivering' THEN
                      (SELECT CASE WHEN done.kind = 'delivered' OR json_extract(done.payload, '$.delivering') IS NULL
                         THEN done.created_at END FROM task_events done
                        WHERE done.scope_id = ?1 AND done.task_id = t.id AND done.kind IN ('done', 'delivered')
                        ORDER BY done.created_at DESC, done.id DESC LIMIT 1)
                      ELSE t.done_at END AS done_cutoff,
                    (SELECT group_concat(s.stage) FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id) AS own_stages,
                    EXISTS (SELECT 1 FROM engine_sends e
                      WHERE e.scope_id = ?1 AND e.task_id = t.id
                        AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                        AND e.state IN ('sending', 'failed')) AS unfinished_stage_send,
                    (p.merged_at IS NOT NULL AND EXISTS (SELECT 1 FROM engine_marks am
                      WHERE am.scope_id = ?1 AND lower(am.repo_path) = lower(p.repo)
                        AND am.number = p.number AND am.rule = 'auto_merge_request'
                        AND lower(am.head_sha) = lower(COALESCE(p.head_sha, ''))
                        AND COALESCE(json_extract(am.detail, '$.audited'), 0) <> 1))
                        AS pending_auto_merge_audit,
                    EXISTS (SELECT 1 FROM engine_marks m
                      JOIN engine_marks o ON o.scope_id = ?1
                        AND o.forge = m.forge AND o.host = m.host
                        AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                        AND o.head_sha = 'stack_order'
                      JOIN tasks ot ON ot.scope_id = ?1
                        AND ot.id = json_extract(o.detail, '$.task')
                      WHERE m.scope_id = ?1 AND lower(m.repo_path) = lower(p.repo)
                        AND m.number = p.number
                        AND m.head_sha IN ('stack_order', 'stack_order_member')
                        AND m.rule LIKE 'stack_order:%'
                        AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                          OR (m.head_sha = 'stack_order_member'
                              AND CAST(o.number AS TEXT) = CAST(
                                  json_extract(m.detail, '$.parent') AS TEXT)))
                        AND COALESCE(json_extract(o.detail, '$.closed'), 0) <> 1
                        AND (ot.status NOT IN ('done', 'cancelled')
                          OR COALESCE(json_extract(o.detail, '$.closing'), 0) = 1))
                        AS pending_stack_order,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.scope_id = ?1
                      AND s.task_id = t.id)
                        AS waiting_since,
                    (SELECT json_extract(s.detail, '$.sha') FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id AND s.stage = 'merged') AS
                        merged_sha
               FROM tasks t
               JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = t.id
               JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
               WHERE t.scope_id = ?1
                AND ((CASE WHEN ?2 IS NULL THEN t.status NOT IN ('done', 'cancelled')
                           ELSE t.status <> 'cancelled' AND t.updated_at >= ?2 END)
                     OR EXISTS (
                         SELECT 1 FROM engine_sends e
                          WHERE e.scope_id = ?1 AND e.task_id = t.id
                            AND e.rule IN ('stage_merged', 'release_stage', 'deploy_stage')
                            AND e.state IN ('sending', 'failed'))
                     OR EXISTS (
                         SELECT 1 FROM engine_marks am
                          WHERE am.scope_id = ?1 AND lower(am.repo_path) = lower(p.repo)
                            AND am.number = p.number AND am.rule = 'auto_merge_request'
                            AND p.state = 'merged'
                            AND lower(am.head_sha) = lower(p.head_sha)
                            AND COALESCE(json_extract(am.detail, '$.audited'), 0) <> 1)
                     OR EXISTS (
                         SELECT 1 FROM engine_marks m
                         JOIN engine_marks o ON o.scope_id = ?1
                           AND o.forge = m.forge AND o.host = m.host
                           AND lower(o.repo_path) = lower(m.repo_path) AND o.rule = m.rule
                           AND o.head_sha = 'stack_order'
                         JOIN tasks ot ON ot.scope_id = ?1
                           AND ot.id = json_extract(o.detail, '$.task')
                          WHERE m.scope_id = ?1 AND lower(m.repo_path) = lower(p.repo)
                            AND m.number = p.number
                            AND m.head_sha IN ('stack_order', 'stack_order_member')
                            AND m.rule LIKE 'stack_order:%'
                            AND ((m.head_sha = 'stack_order' AND o.number = m.number)
                              OR (m.head_sha = 'stack_order_member'
                                  AND CAST(o.number AS TEXT) = CAST(
                                      json_extract(m.detail, '$.parent') AS TEXT)))
                            AND COALESCE(json_extract(o.detail, '$.closed'), 0) <> 1
                            AND (ot.status NOT IN ('done', 'cancelled')
                              OR COALESCE(json_extract(o.detail, '$.closing'), 0) = 1)))
                AND p.number IS NOT NULL
                AND NOT (p.linked_at <= COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR json_extract(done.payload, '$.delivering') IS NULL
                                      THEN done.created_at END
                       FROM task_events done
                      WHERE done.scope_id = ?1 AND done.task_id = t.id
                        AND done.kind IN ('done', 'delivered')
                      ORDER BY done.created_at DESC, done.id DESC LIMIT 1))
                    AND EXISTS (SELECT 1 FROM task_prs late
                      WHERE late.scope_id = ?1 AND late.task_id = t.id
                        AND late.number IS NOT NULL AND late.state <> 'closed'
                        AND late.linked_at > COALESCE(t.done_at, (SELECT CASE WHEN done.kind = 'delivered' OR json_extract(done.payload, '$.delivering') IS NULL
                                       THEN done.created_at END
                          FROM task_events done
                         WHERE done.scope_id = ?1 AND done.task_id = t.id
                           AND done.kind IN ('done', 'delivered')
                         ORDER BY done.created_at DESC, done.id DESC LIMIT 1))))
                AND d.stages <> '[]' AND d.github_enabled = 1 AND d.repo IS NOT NULL",
        )
        .bind(in_scope)
        .bind(settled.map(ts::enc))
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let (tasks, prs, deliveries) = self.in_flight_parts(&rows).await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = uuid_of(row.try_get("id")?)?;
            let url: &str = row.try_get("url")?;
            let waiting: Option<&str> = row.try_get("waiting_since")?;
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
            let cutoff = row
                .try_get::<Option<&str>, _>("done_cutoff")?
                .map(ts::dec)
                .transpose()?;
            if cutoff.is_some_and(|done| pr.number.is_some() && pr.linked_at > done) {
                task.delivery_stage = own_stages_max(row.try_get("own_stages")?)?;
            }
            let waiting_since = waiting.map(ts::dec).transpose()?.unwrap_or(task.updated_at);
            out.push(InFlight {
                task,
                pr,
                delivery,
                waiting_since,
                merged_sha,
            });
        }
        out.sort_by_key(|f| (f.waiting_since, f.task.id, f.pr.position));
        Ok(out)
    }

    pub(super) async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE scope_id = ?1 AND status NOT IN ('done', 'cancelled')
               AND EXISTS (SELECT 1 FROM project_delivery d
                            WHERE d.scope_id = ?1 AND d.project_id = tasks.project_id
                              AND d.stages <> '[]'
                              AND d.github_enabled = 1 AND d.repo = ?2)
             ORDER BY created_at, id"
        ))
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let listed = serde_json::to_string(numbers).expect("numbers serialize");
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT number FROM task_prs
              WHERE scope_id = ?1 AND repo = ?2
                AND number IN (SELECT value FROM json_each(?3))",
        )
        .bind(in_scope)
        .bind(repo)
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let previous = sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE scope_id = ?1 AND repo = ?2 AND number = ?3"
        ))
        .bind(in_scope)
        .bind(&s.repo)
        .bind(s.number)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(pr_from)
        .transpose()?;
        let Some(previous) = previous else {
            tx.rollback().await?;
            return Ok(None);
        };
        // The tasks holding the PR at another head: the snapshot is a push to each.
        let pushed: Vec<String> = if s.head_sha.is_empty() {
            Vec::new()
        } else {
            sqlx::query_scalar(
                "SELECT task_id FROM task_prs
                  WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND head_sha IS NOT ?4",
            )
            .bind(in_scope)
            .bind(&s.repo)
            .bind(s.number)
            .bind(&s.head_sha)
            .fetch_all(&mut *tx)
            .await?
        };
        for task in &pushed {
            let pr = (s.repo.as_str(), s.number, s.head_sha.as_str());
            super::task_spans::observe_push(&mut tx, in_scope, uuid_of(task)?, pr, now).await?;
        }
        sqlx::query(
            "UPDATE task_prs
                SET ci_state = CASE WHEN head_sha IS ?3 THEN ci_state ELSE 'none' END,
                    ci_failing = CASE WHEN head_sha IS ?3 THEN ci_failing ELSE '[]' END,
                    head_ref = ?2, head_sha = ?3, base_ref = ?4, title = ?5, state = ?6,
                    merged_at = ?7, merge_commit_sha = ?8, mergeable = COALESCE(?9, mergeable),
                    checked_at = ?10, default_branch = COALESCE(?13, default_branch),
                    closed_at = CASE WHEN ?6 = 'open' THEN NULL
                                     ELSE COALESCE(closed_at, ?7, ?10) END
              WHERE scope_id = ?1 AND repo = ?11 AND number = ?12",
        )
        .bind(in_scope)
        .bind(&s.head_ref)
        .bind(&s.head_sha)
        .bind(&s.base_ref)
        .bind(cap_chars(&s.title, PR_TITLE_MAX))
        .bind(s.state.as_str())
        .bind(s.merged_at.map(ts::enc))
        .bind(&s.merge_commit_sha)
        .bind(&s.mergeable)
        .bind(ts::enc(now))
        .bind(&s.repo)
        .bind(s.number)
        .bind(s.default_branch.as_deref().map(|b| cap_chars(b, 255)))
        .execute(&mut *tx)
        .await?;
        // The PR's opening time moves the task's first push (`task_flow.first_push_at`).
        if let Some(opened) = s.opened_at {
            let task: Option<String> = sqlx::query_scalar(
                "UPDATE task_prs SET opened_at = ?4
                  WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND opened_at IS NOT ?4
                  RETURNING task_id",
            )
            .bind(in_scope)
            .bind(&s.repo)
            .bind(s.number)
            .bind(ts::enc(opened))
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(task) = task {
                super::task_flow::refresh_task_flow(&mut tx, in_scope, uuid_of(&task)?).await?;
            }
        }
        tx.commit().await?;
        Ok(Some(previous))
    }

    pub(super) async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The task's PR, named by repo and number, still at this head (CI is read per head
        // SHA; two PRs of one task can share a head).
        let pr = match task_locked(&mut tx, in_scope, w.task).await? {
            Some(_) => prs_of(&mut tx, in_scope, w.task)
                .await?
                .into_iter()
                .find(|p| {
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
        observe_ci(&mut tx, in_scope, w).await?;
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
            "UPDATE task_prs SET ci_state = ?2, ci_failing = ?3, checked_at = ?4,
                    ci_failing_since = CASE ?2 WHEN 'failing' THEN COALESCE(ci_failing_since, ?4)
                                               WHEN 'passing' THEN NULL
                                               ELSE ci_failing_since END
              WHERE scope_id = ?1 AND task_id = ?5 AND url = ?6",
        )
        .bind(in_scope)
        .bind(w.state.as_str())
        .bind(serde_json::to_string(&w.failing).expect("strings serialize"))
        .bind(ts::enc(w.now))
        .bind(w.task.to_string())
        .bind(&pr.url)
        .execute(&mut *tx)
        .await?;
        let changed = previous != w.state;
        if changed {
            let pr = (w.repo.as_str(), w.number, w.head_sha.as_str());
            let state = w.state.as_str();
            super::task_spans::observe_ci(&mut tx, in_scope, w.task, pr, state, w.now).await?;
        }
        let mut noted = false;
        if changed {
            if w.state == CiState::Failing
                && let Some(note) = &w.note
            {
                let sent: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM task_events
                      WHERE scope_id = ?1 AND task_id = ?2 AND kind = 'ci_changed'
                        AND json_extract(payload, '$.state') = 'failing'
                        AND json_extract(payload, '$.head_sha') = ?3",
                )
                .bind(in_scope)
                .bind(w.task.to_string())
                .bind(&w.head_sha)
                .fetch_one(&mut *tx)
                .await?;
                if sent == 0 {
                    insert_message(&mut tx, in_scope, note, None).await?;
                    noted = true;
                }
            }
            insert_event(&mut tx, in_scope, &ci_changed_event(w, pr.number), None).await?;
        }
        tx.commit().await?;
        Ok(Some(CiWritten {
            previous,
            changed,
            noted,
        }))
    }

    pub(super) async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        if task_locked(&mut tx, in_scope, w.task).await?.is_none() {
            tx.rollback().await?;
            return Ok(false);
        }
        let linked: Option<(String, String, String)> = sqlx::query_as(
            "SELECT repo, codex_commits, codex_clean_commits FROM task_prs
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?4",
        )
        .bind(in_scope)
        .bind(w.task.to_string())
        .bind(w.number)
        .bind(&w.repo)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((repo, codex, clean)) = linked.filter(|(r, _, _)| *r == w.repo) else {
            tx.rollback().await?;
            return Ok(false);
        };
        let rounds = w.rounds.unwrap_or(0);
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
            observe_reviews(&mut tx, in_scope, w, &merged[known.len()..]).await?;
        }
        let (lower, base) = crate::store::recount_base(w, &known);
        let mut moved = 0;
        if merged != known || merged_clean != known_clean {
            moved += sqlx::query(
                "UPDATE task_prs SET codex_commits = ?2, codex_clean_commits = ?7
                  WHERE scope_id = ?1 AND task_id = ?3 AND number = ?4 AND repo = ?6
                    AND codex_commits = ?5 AND codex_clean_commits = ?8",
            )
            .bind(in_scope)
            .bind(merged.join(" "))
            .bind(w.task.to_string())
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
                SET review_state = ?2,
                    review_comment_cursor = MAX(review_comment_cursor, ?3),
                    review_cursor = MAX(review_cursor, ?4),
                    review_rounds = CASE
                        WHEN ?14 AND review_rounds = ?15 AND review_requested_head IS ?16 THEN ?5
                        ELSE MAX(review_rounds, ?5) END,
                    review_next_counted = COALESCE(?13, review_next_counted)
              WHERE scope_id = ?1 AND task_id = ?6 AND number = ?7 AND repo = ?12
                AND (review_state <> ?8 OR review_comment_cursor < ?9 OR review_cursor < ?10
                     OR review_rounds < ?11
                     OR (?14 AND review_rounds = ?15 AND review_requested_head IS ?16
                         AND review_rounds <> ?5)
                     OR (?13 IS NOT NULL AND review_next_counted IS NOT ?13))",
        )
        .bind(in_scope)
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(rounds)
        .bind(w.task.to_string())
        .bind(w.number)
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(rounds)
        .bind(&w.repo)
        .bind(w.next_counted)
        .bind(lower)
        .bind(base.map(|b| b.rounds))
        .bind(base.and_then(|b| b.requested_head.as_deref()))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let now = ts::enc(w.now);
        for f in &w.findings {
            moved += sqlx::query(
                "INSERT INTO review_findings
                    (scope_id, task_id, repo, number, comment_id, severity, author, title, path,
                     line, url, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT (task_id, comment_id) DO NOTHING",
            )
            .bind(in_scope)
            .bind(w.task.to_string())
            .bind(&repo)
            .bind(w.number)
            .bind(f.comment_id)
            .bind(f.severity.as_str())
            .bind(cap_chars(&f.author, FINDING_TEXT_MAX))
            .bind(cap_chars(&f.title, FINDING_TEXT_MAX))
            .bind(f.path.as_deref().map(|p| cap_chars(p, FINDING_TEXT_MAX)))
            .bind(f.line)
            .bind(f.url.as_deref())
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        for (comment, state) in &w.settled {
            moved += sqlx::query(
                "UPDATE review_findings SET state = ?2, updated_at = ?3
                  WHERE scope_id = ?1 AND task_id = ?4 AND comment_id = ?5 AND state = 'open'
                    AND state <> ?6",
            )
            .bind(in_scope)
            .bind(state.as_str())
            .bind(&now)
            .bind(w.task.to_string())
            .bind(comment)
            .bind(state.as_str())
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        if moved == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let pr = (w.repo.as_str(), w.number);
        super::task_spans::reviews_seen(&mut tx, in_scope, w.task, pr, &w.codex_commits, w.now)
            .await?;
        if let Some(note) = &w.note {
            insert_message(&mut tx, in_scope, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let task = w.task.to_string();
        let done = match &w.mark {
            ReviewMark::Request { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = ?4,
                            review_rounds = MAX(review_rounds, ?5)
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?6 AND state = 'open' AND head_sha = ?4
                        AND review_requested_head IS NOT ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Rerequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = ?4,
                            review_rounds = MAX(review_rounds, ?5)
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?6 AND state = 'open' AND head_sha = ?4",
                )
                .bind(in_scope)
                .bind(&task)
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
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?5 AND state = 'open'
                        AND head_sha = ?4 AND review_requested_head = ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Unrequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = NULL, review_rounds = ?5
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?6 AND review_requested_head = ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Wanted { head } => {
                sqlx::query(
                    "UPDATE task_prs SET review_wanted_head = ?4
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?5 AND state = 'open' AND head_sha = ?4
                        AND review_wanted_head IS NOT ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapReached => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_reached = 1
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?4 AND review_cap_reached = 0",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapNoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = 1
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?4 AND review_cap_noted = 0",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::CapUnnoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = 0
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?4 AND review_cap_noted = 1",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(&w.repo)
.execute(&mut *tx)
                .await?
            }
            ReviewMark::Diff { head, hash } => {
                sqlx::query(
                    "UPDATE task_prs SET review_diff_head = ?4, review_diff_hash = ?5
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND repo = ?6 AND state = 'open' AND head_sha = ?4
                        AND (review_diff_head IS NOT ?4 OR review_diff_hash IS NOT ?5)",
                )
                .bind(in_scope)
                .bind(&task)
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
                super::task_spans::review_requested(&mut tx, in_scope, w.task, pr, *rounds, w.at)
                    .await?;
            }
            ReviewMark::Unrequest { head, .. } => {
                let pr = (w.repo.as_str(), w.number, head.as_str());
                super::task_spans::review_unrequested(&mut tx, in_scope, w.task, pr, w.at).await?;
            }
            _ => {}
        }
        if let Some(note) = &w.note {
            insert_message(&mut tx, in_scope, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn review_findings(&self, task: TaskId) -> StoreResult<Vec<ReviewFinding>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT f.task_id, f.repo, f.number, f.comment_id, f.severity, f.state, f.author,
                    f.title, f.path, f.line, f.url, f.created_at, f.updated_at
               FROM review_findings f
               JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = f.task_id AND p.repo = f.repo
                              AND p.number = f.number
              WHERE f.scope_id = ?1 AND f.task_id = ?2
              ORDER BY f.comment_id",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(ReviewFinding {
                task_id: uuid_of(row.try_get("task_id")?)?,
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
                created_at: ts::dec(row.try_get("created_at")?)?,
                updated_at: ts::dec(row.try_get("updated_at")?)?,
            })
        })
        .collect()
    }

    pub(super) async fn reviewed_open_prs(&self) -> StoreResult<Vec<TaskPr>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs
             WHERE scope_id = ?1 AND number IS NOT NULL AND state = 'open' AND review_rounds > 0
               AND EXISTS (SELECT 1 FROM tasks t WHERE t.scope_id = ?1 AND t.id = task_prs.task_id
                             AND t.status NOT IN ('done', 'cancelled'))
             ORDER BY task_id"
        ))
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let current: Option<String> = sqlx::query_scalar(
            "SELECT state FROM github_health WHERE scope_id = ?1 AND scope = ?2",
        )
        .bind(in_scope)
        .bind(scope)
        .fetch_optional(&mut *tx)
        .await?;
        let ok = state == HealthState::Ok;
        let changed = match current.as_deref() {
            Some(c) => c != state.as_str(),
            None => !ok,
        };
        sqlx::query(
            "INSERT INTO github_health (scope_id, scope, state, since, until, last_ok_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (scope_id, scope) DO UPDATE
                SET since = CASE WHEN github_health.state = excluded.state
                                 THEN github_health.since ELSE excluded.since END,
                    state = excluded.state,
                    until = excluded.until,
                    last_ok_at = COALESCE(excluded.last_ok_at, github_health.last_ok_at)",
        )
        .bind(in_scope)
        .bind(scope)
        .bind(state.as_str())
        .bind(ts::enc(now))
        .bind(until.map(ts::enc))
        .bind(ok.then(|| ts::enc(now)))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT scope, state, since, until, last_ok_at, token_expires_at, token_expires_label
               FROM github_health WHERE scope_id = ?1 ORDER BY scope",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            let opt = |col: &str| -> StoreResult<Option<OffsetDateTime>> {
                row.try_get::<Option<&str>, _>(col)?
                    .map(ts::dec)
                    .transpose()
            };
            Ok(GithubHealth {
                scope: row.try_get("scope")?,
                state: parse_text(row.try_get("state")?)?,
                since: ts::dec(row.try_get("since")?)?,
                until: opt("until")?,
                last_ok_at: opt("last_ok_at")?,
                token_expires_at: opt("token_expires_at")?,
                token_expires_label: row.try_get("token_expires_label")?,
            })
        })
        .collect()
    }

    pub(super) async fn set_github_token_expiry(
        &self,
        expiry: Option<(OffsetDateTime, &str)>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let found = sqlx::query(
            "UPDATE github_health SET token_expires_at = ?2, token_expires_label = ?3
              WHERE scope_id = ?1 AND scope = 'token'",
        )
        .bind(in_scope)
        .bind(expiry.map(|e| ts::enc(e.0)))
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET stacked_on_task = ?3, stacked_on_number = ?4
              WHERE scope_id = ?1 AND url = ?2 AND (stacked_on_task IS NOT ?3
                OR stacked_on_number IS NOT ?4)",
        )
        .bind(in_scope)
        .bind(url)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let row = sqlx::query(
            "SELECT url, head_sha, merge_queue_state, merge_queue_position, merge_queue_head,
                    merge_queue_at
               FROM task_prs WHERE scope_id = ?1 AND task_id = ?2 AND repo = ?3 AND number = ?4",
        )
        .bind(in_scope)
        .bind(w.task.to_string())
        .bind(&w.repo)
        .bind(w.number)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let head: Option<String> = row.try_get("head_sha")?;
        let at: Option<OffsetDateTime> = row
            .try_get::<Option<&str>, _>("merge_queue_at")?
            .map(ts::dec)
            .transpose()?;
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
            "UPDATE task_prs SET merge_queue_state = ?3, merge_queue_position = ?4,
                    merge_queue_head = ?5, merge_queue_at = ?6
              WHERE scope_id = ?1 AND task_id = ?2 AND url = ?7",
        )
        .bind(in_scope)
        .bind(w.task.to_string())
        .bind(w.queue.as_ref().map(|q| q.state.as_str()))
        .bind(w.queue.as_ref().map(|q| q.position))
        .bind(&w.head_sha)
        .bind(ts::enc(w.observed_at))
        .bind(&url)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(before != w.queue))
    }

    pub(super) async fn prs_by_heads(
        &self,
        heads: &[(String, String)],
    ) -> StoreResult<Vec<TaskPr>> {
        if heads.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE scope_id = ?1 AND (repo, head_ref) IN (
                SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                  FROM json_each(?2))
              ORDER BY linked_at, url"
        ))
        .bind(self.db.scope())
        .bind(serde_json::to_string(heads).expect("strings serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(pr_from)
        .collect()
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
                " FROM task_prs WHERE scope_id = ?1 AND repo = ?2 AND head_ref = ?3 ORDER BY
                 linked_at, url"
            ),
            crate::store::BranchSide::Base => concat!(
                "SELECT ",
                pr_cols!(),
                " FROM task_prs WHERE scope_id = ?1 AND repo = ?2 AND base_ref = ?3 ORDER BY
                 linked_at, url"
            ),
        };
        sqlx::query(sql)
            .bind(self.db.scope())
            .bind(repo)
            .bind(branch)
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(pr_from)
            .collect()
    }

    pub(super) async fn clear_pr_stack_parent(&self, url: &str) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET stacked_on_task = NULL, stacked_on_number = NULL
              WHERE scope_id = ?1 AND url = ?2 AND (stacked_on_task IS NOT NULL
                OR stacked_on_number IS NOT NULL)",
        )
        .bind(in_scope)
        .bind(url)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn claim_restack(&self, url: &str, parent_sha: &str) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET restack_sha = ?3 WHERE scope_id = ?1 AND url = ?2
             AND restack_sha IS NOT ?3",
        )
        .bind(in_scope)
        .bind(url)
        .bind(parent_sha)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}
