//! Delivery's GitHub source: ETags, the in-flight set, PR snapshots, CI, reviews and health.

use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{
    CiState, GithubHealth, HealthState, Message, ProjectDelivery, ProjectId, ReviewFinding,
    ReviewMarks, Task, TaskEvent, TaskId, TaskPr, merge_commits,
};
use crate::store::{
    CiWrite, CiWritten, FINDING_TEXT_MAX, InFlight, PR_TITLE_MAX, PendingPrMerge, PrSnapshot,
    ReviewMark, ReviewMarkWrite, ReviewWrite, StoreResult, cap_chars, ci_changed_event,
};

use super::SqliteStore;
use super::common::{
    delivery_from, insert_event, insert_message, parse_text, pr_from, prs_of, task_from,
    task_locked, ts, uuid_of,
};

/// The project's stored delivery settings.
async fn delivery_of(
    conn: &mut SqliteConnection,
    in_scope: &str,
    project: ProjectId,
) -> StoreResult<Option<ProjectDelivery>> {
    sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2"
    ))
    .bind(in_scope)
    .bind(project.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()
}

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
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id, p.url AS url,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.scope_id = ?1
                      AND s.task_id = t.id)
                        AS waiting_since,
                    (SELECT json_extract(s.detail, '$.sha') FROM task_stages s
                      WHERE s.scope_id = ?1 AND s.task_id = t.id AND s.stage = 'merged') AS
                        merged_sha
               FROM tasks t
               JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = t.id
               JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
              WHERE t.scope_id = ?1 AND t.status NOT IN ('done', 'cancelled')
                AND p.number IS NOT NULL
                AND d.stages <> '[]' AND d.github_enabled = 1 AND d.repo IS NOT NULL",
        )
        .bind(in_scope)
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = uuid_of(row.try_get("id")?)?;
            let url: &str = row.try_get("url")?;
            let waiting: Option<&str> = row.try_get("waiting_since")?;
            let merged_sha: Option<String> = row.try_get("merged_sha")?;
            let pr = prs_of(&mut conn, in_scope, id)
                .await?
                .into_iter()
                .find(|p| p.url == url);
            let (Some(task), Some(pr)) = (task_locked(&mut conn, in_scope, id).await?, pr) else {
                continue;
            };
            let Some(delivery) = delivery_of(&mut conn, in_scope, task.project_id).await? else {
                continue;
            };
            let Some(last) = delivery.last_stage() else {
                continue;
            };
            if task.delivery_stage.is_some_and(|s| s >= last) {
                continue;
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
        let linked: Option<(String, String)> = sqlx::query_as(
            "SELECT repo, codex_commits FROM task_prs
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3",
        )
        .bind(in_scope)
        .bind(w.task.to_string())
        .bind(w.number)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((repo, codex)) = linked.filter(|(r, _)| *r == w.repo) else {
            tx.rollback().await?;
            return Ok(false);
        };
        let rounds = w.rounds.unwrap_or(0);
        let known = ReviewMarks::parse_codex(&codex);
        let merged = merge_commits(&known, &w.codex_commits);
        let mut moved = 0;
        if merged != known {
            moved += sqlx::query(
                "UPDATE task_prs SET codex_commits = ?2
                  WHERE scope_id = ?1 AND task_id = ?3 AND number = ?4 AND codex_commits = ?5",
            )
            .bind(in_scope)
            .bind(merged.join(" "))
            .bind(w.task.to_string())
            .bind(w.number)
            .bind(&codex)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        moved += sqlx::query(
            "UPDATE task_prs
                SET review_state = ?2,
                    review_comment_cursor = MAX(review_comment_cursor, ?3),
                    review_cursor = MAX(review_cursor, ?4),
                    review_rounds = MAX(review_rounds, ?5)
              WHERE scope_id = ?1 AND task_id = ?6 AND number = ?7
                AND (review_state <> ?8 OR review_comment_cursor < ?9 OR review_cursor < ?10
                     OR review_rounds < ?11)",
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
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open' AND head_sha = ?4
                        AND review_requested_head IS NOT ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Unrequest { head, rounds } => {
                sqlx::query(
                    "UPDATE task_prs SET review_requested_head = NULL, review_rounds = ?5
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND review_requested_head = ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .bind(rounds)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Wanted { head } => {
                sqlx::query(
                    "UPDATE task_prs SET review_wanted_head = ?4
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open' AND head_sha = ?4
                        AND review_wanted_head IS NOT ?4",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .bind(head)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapReached => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_reached = 1
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND review_cap_reached = 0",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapNoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = 1
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND review_cap_noted = 0",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::CapUnnoted => {
                sqlx::query(
                    "UPDATE task_prs SET review_cap_noted = 0
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND review_cap_noted = 1",
                )
                .bind(in_scope)
                .bind(&task)
                .bind(w.number)
                .execute(&mut *tx)
                .await?
            }
            ReviewMark::Diff { head, hash, heads } => {
                sqlx::query(
                    "UPDATE task_prs SET review_diff_head = ?4, review_diff_hash = ?5,
                            review_diff_heads = ?6
                      WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open' AND head_sha = ?4
                        AND (review_diff_head IS NOT ?4 OR review_diff_hash IS NOT ?5)",
                )
                .bind(in_scope)
                .bind(&task)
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
            "SELECT scope, state, since, until, last_ok_at FROM github_health
             WHERE scope_id = ?1 ORDER BY scope",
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

    pub(super) async fn claim_auto_merge(
        &self,
        task: TaskId,
        number: i64,
        head: &str,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_head = ?4
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open'
                AND head_sha = ?4 AND auto_merge_head IS NOT ?4",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_blockers = ?4
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3
                AND auto_merge_blockers IS NOT ?4",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT url, number, auto_merge_head, auto_merge_blockers, auto_merge_paused,
                    auto_merge_update_head, auto_merge_update_error, auto_merge_native_head,
                    auto_merge_native_error, auto_merge_denied_head, auto_merge_denied, auto_merge_receipts
               FROM task_prs
              WHERE scope_id = ?1 AND task_id = ?2 ORDER BY url",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_paused = ?4
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND auto_merge_paused <> ?4",
        )
        .bind(in_scope)
        .bind(task.to_string())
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
                "UPDATE task_prs SET auto_merge_update_head = ?4, auto_merge_update_error = NULL
                  WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open'
                    AND head_sha = ?4 AND auto_merge_update_head IS NOT ?4",
                None,
            ),
            AutoMergeMark::UpdateFailed(why) => (
                "UPDATE task_prs SET auto_merge_update_error = ?5
                  WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3
                    AND auto_merge_update_head = ?4 AND auto_merge_update_error IS NOT ?5",
                Some(why.as_str()),
            ),
            AutoMergeMark::Native => (
                "UPDATE task_prs SET auto_merge_native_head = ?4, auto_merge_native_error = NULL
                  WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND state = 'open'
                    AND head_sha = ?4 AND auto_merge_native_head IS NOT ?4",
                None,
            ),
            AutoMergeMark::NativeFailed(why) => (
                "UPDATE task_prs SET auto_merge_native_error = ?5
                  WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3
                    AND auto_merge_native_head = ?4 AND auto_merge_native_error IS NOT ?5",
                Some(why.as_str()),
            ),
            AutoMergeMark::Denied(why) => (
                "UPDATE task_prs SET auto_merge_denied_head = ?4, auto_merge_denied = ?5
                  WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3 AND head_sha = ?4
                    AND auto_merge_denied_head IS NOT ?4",
                Some(why.as_str()),
            ),
        };
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let mut q = sqlx::query(sql)
            .bind(in_scope)
            .bind(task.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE task_prs SET auto_merge_receipts = ?4
              WHERE scope_id = ?1 AND task_id = ?2 AND number = ?3
                AND auto_merge_receipts IS NOT ?4",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .bind(number)
        .bind(text)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}
