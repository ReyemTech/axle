//! Delivery's GitHub source: ETags, the in-flight set, PR snapshots, CI, reviews and health.

use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{
    CiState, GithubHealth, HealthState, Message, ProjectDelivery, ProjectId, ReviewFinding,
    ReviewMarks, Task, TaskEvent, TaskId, TaskPr, merge_commits,
};
use crate::store::{
    CiWrite, CiWritten, FINDING_TEXT_MAX, InFlight, PR_TITLE_MAX, PendingPrMerge, PrSnapshot,
    ReviewMark, ReviewMarkWrite, ReviewWrite, StoreResult, cap_chars, ci_changed_event,
};

use super::PostgresStore;
use super::common::{
    begin, delivery_from, insert_event, insert_message, parse_text, pr_from, prs_of, task_from,
    task_lock, task_locked,
};

/// The project's stored delivery settings.
async fn delivery_of(
    conn: &mut PgConnection,
    project: ProjectId,
) -> StoreResult<Option<ProjectDelivery>> {
    sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = $1"
    ))
    .bind(project.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()
}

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
        let mut conn = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.task_id = t.id)
                        AS waiting_since,
                    (SELECT s.detail->>'sha' FROM task_stages s
                      WHERE s.task_id = t.id AND s.stage = 'merged') AS merged_sha
               FROM tasks t
               JOIN task_prs p ON p.task_id = t.id
               JOIN project_delivery d ON d.project_id = t.project_id
              WHERE t.status NOT IN ('done', 'cancelled')
                AND p.number IS NOT NULL
                AND d.stages <> '[]'::jsonb AND d.github_enabled AND d.repo IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = row.try_get::<Uuid, _>("id")?.into();
            let url: &str = row.try_get("url")?;
            let waiting: Option<OffsetDateTime> = row.try_get("waiting_since")?;
            let merged_sha: Option<String> = row.try_get("merged_sha")?;
            let task = sqlx::query(concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks WHERE id = $1"
            ))
            .bind(id.as_uuid())
            .fetch_optional(&mut *conn)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
            let pr = prs_of(&mut conn, id)
                .await?
                .into_iter()
                .find(|p| p.url == url);
            let (Some(task), Some(pr)) = (task, pr) else {
                continue;
            };
            let Some(delivery) = delivery_of(&mut conn, task.project_id).await? else {
                continue;
            };
            let Some(last) = delivery.last_stage() else {
                continue;
            };
            if task.delivery_stage.is_some_and(|s| s >= last) {
                continue;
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
        let previous = pr.ci_state;
        if previous == w.state && pr.ci_failing == w.failing {
            tx.rollback().await?;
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
        let linked: Option<(String, String)> = sqlx::query_as(
            "SELECT repo, codex_commits FROM task_prs WHERE task_id = $1 AND number = $2",
        )
        .bind(w.task.as_uuid())
        .bind(w.number)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((repo, codex)) = linked.filter(|(r, _)| *r == w.repo) else {
            tx.rollback().await?;
            return Ok(false);
        };
        let known = ReviewMarks::parse_codex(&codex);
        let merged = merge_commits(&known, &w.codex_commits);
        let mut moved = 0;
        if merged != known {
            moved += sqlx::query(
                "UPDATE task_prs SET codex_commits = $1
                  WHERE task_id = $2 AND number = $3 AND codex_commits = $4",
            )
            .bind(merged.join(" "))
            .bind(w.task.as_uuid())
            .bind(w.number)
            .bind(&codex)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        moved += sqlx::query(
            "UPDATE task_prs
                SET review_state = $1,
                    review_comment_cursor = GREATEST(review_comment_cursor, $2),
                    review_cursor = GREATEST(review_cursor, $3),
                    review_rounds = GREATEST(review_rounds, $6)
              WHERE task_id = $4 AND number = $5
                AND (review_state <> $1 OR review_comment_cursor < $2 OR review_cursor < $3
                     OR review_rounds < $6)",
        )
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(w.task.as_uuid())
        .bind(w.number)
        .bind(w.rounds.unwrap_or(0))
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
        if let Some(note) = &w.note {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn mark_review(&self, w: &ReviewMarkWrite) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let task = w.task.as_uuid();
        let done = match &w.mark {
            ReviewMark::Request { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = $3,
                            review_rounds = GREATEST(review_rounds, $4)
                      WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                        AND review_requested_head IS DISTINCT FROM $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Unrequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = NULL, review_rounds = $4
                      WHERE task_id = $1 AND number = $2 AND review_requested_head = $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Wanted { head } => {
                sqlx::query(
                    "UPDATE task_prs SET review_wanted_head = $3
                      WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                        AND review_wanted_head IS DISTINCT FROM $3",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapReached => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_reached = true
                      WHERE task_id = $1 AND number = $2 AND NOT review_cap_reached",
                )
                .bind(task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapNoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = true
                      WHERE task_id = $1 AND number = $2 AND NOT review_cap_noted",
                )
                .bind(task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapUnnoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = false
                      WHERE task_id = $1 AND number = $2 AND review_cap_noted",
                )
                .bind(task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Diff { head, hash, heads } => {
                sqlx::query(
                    "UPDATE task_prs SET review_diff_head = $3, review_diff_hash = $4,
                            review_diff_heads = $5
                      WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                        AND (review_diff_head IS DISTINCT FROM $3
                             OR review_diff_hash IS DISTINCT FROM $4)",
                )
                .bind(task)
                .bind(w.number)
                .bind(head)
                .bind(hash)
                .bind(heads.join(" "))
                .execute(&mut *tx)
                .await?
            }
        }
        .rows_affected();
        if done != 1 {
            tx.rollback().await?;
            return Ok(false);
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
            "SELECT scope, state, since, until, last_ok_at FROM github_health ORDER BY scope",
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
            })
        })
        .collect()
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

    pub(super) async fn claim_auto_merge(
        &self,
        task: TaskId,
        number: i64,
        head: &str,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_head = $3
              WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                AND auto_merge_head IS DISTINCT FROM $3",
        )
        .bind(task.as_uuid())
        .bind(number)
        .bind(head)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn set_auto_merge_blockers(
        &self,
        task: TaskId,
        number: i64,
        blockers: Option<&[String]>,
    ) -> StoreResult<bool> {
        let text = blockers
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| crate::store::StoreError::Corrupt(format!("auto_merge_blockers: {e}")))?;
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_blockers = $3
              WHERE task_id = $1 AND number = $2 AND auto_merge_blockers IS DISTINCT FROM $3",
        )
        .bind(task.as_uuid())
        .bind(number)
        .bind(text)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn auto_merge_rows(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<crate::store::AutoMergeRow>> {
        sqlx::query(
            "SELECT url, number, auto_merge_head, auto_merge_blockers, auto_merge_paused,
                    auto_merge_update_head, auto_merge_update_error, auto_merge_native_head,
                    auto_merge_native_error, auto_merge_denied_head, auto_merge_denied, auto_merge_receipts
               FROM task_prs
              WHERE task_id = $1 ORDER BY url",
        )
        .bind(task.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(crate::store::AutoMergeRow {
                url: row.try_get("url")?,
                number: row.try_get("number")?,
                attempted_head: row.try_get("auto_merge_head")?,
                blockers: crate::store::parse_blockers(row.try_get("auto_merge_blockers")?)?,
                paused: row.try_get::<bool, _>("auto_merge_paused")?,
                update_head: row.try_get("auto_merge_update_head")?,
                update_error: row.try_get("auto_merge_update_error")?,
                native_head: row.try_get("auto_merge_native_head")?,
                native_error: row.try_get("auto_merge_native_error")?,
                denied_head: row.try_get("auto_merge_denied_head")?,
                denied: row.try_get("auto_merge_denied")?,
                receipts: crate::store::parse_receipts(row.try_get("auto_merge_receipts")?)?,
            })
        })
        .collect()
    }

    pub(super) async fn set_auto_merge_paused(
        &self,
        task: TaskId,
        number: i64,
        paused: bool,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_paused = $3
              WHERE task_id = $1 AND number = $2 AND auto_merge_paused <> $3",
        )
        .bind(task.as_uuid())
        .bind(number)
        .bind(paused)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn mark_auto_merge(
        &self,
        task: TaskId,
        number: i64,
        head: &str,
        mark: &crate::store::AutoMergeMark,
    ) -> StoreResult<bool> {
        use crate::store::AutoMergeMark;
        let (sql, reason) = match mark {
            AutoMergeMark::Update => (
                "UPDATE task_prs SET auto_merge_update_head = $3, auto_merge_update_error = NULL
                  WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                    AND auto_merge_update_head IS DISTINCT FROM $3",
                None,
            ),
            AutoMergeMark::UpdateFailed(why) => (
                "UPDATE task_prs SET auto_merge_update_error = $4
                  WHERE task_id = $1 AND number = $2 AND auto_merge_update_head = $3
                    AND auto_merge_update_error IS DISTINCT FROM $4",
                Some(why.as_str()),
            ),
            AutoMergeMark::Native => (
                "UPDATE task_prs SET auto_merge_native_head = $3, auto_merge_native_error = NULL
                  WHERE task_id = $1 AND number = $2 AND state = 'open' AND head_sha = $3
                    AND auto_merge_native_head IS DISTINCT FROM $3",
                None,
            ),
            AutoMergeMark::NativeFailed(why) => (
                "UPDATE task_prs SET auto_merge_native_error = $4
                  WHERE task_id = $1 AND number = $2 AND auto_merge_native_head = $3
                    AND auto_merge_native_error IS DISTINCT FROM $4",
                Some(why.as_str()),
            ),
            AutoMergeMark::Denied(why) => (
                "UPDATE task_prs SET auto_merge_denied_head = $3, auto_merge_denied = $4
                  WHERE task_id = $1 AND number = $2 AND head_sha = $3
                    AND auto_merge_denied_head IS DISTINCT FROM $3",
                Some(why.as_str()),
            ),
        };
        let mut tx = begin(&self.db).await?;
        let mut q = sqlx::query(sql)
            .bind(task.as_uuid())
            .bind(number)
            .bind(head);
        if let Some(why) = reason {
            q = q.bind(why);
        }
        let done = q.execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }

    pub(super) async fn set_auto_merge_receipts(
        &self,
        task: TaskId,
        number: i64,
        receipts: Option<&[crate::store::AutoMergeReceipt]>,
    ) -> StoreResult<bool> {
        let text = crate::store::receipts_text(receipts)?;
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_receipts = $3
              WHERE task_id = $1 AND number = $2 AND auto_merge_receipts IS DISTINCT FROM $3",
        )
        .bind(task.as_uuid())
        .bind(number)
        .bind(text)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}
