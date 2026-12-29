//! Task spans on SQLite (see `store::task_spans`). Every writer runs inside the transaction
//! of the change it records; a write transaction is the database's single writer, so the
//! read-then-write steps need no lock of their own.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{DelegationId, TaskEvent, TaskId};
use crate::store::{
    CiStep, NewSpan, RebuiltSpan, ReplayEnd, SPAN_BACKFILL, SPAN_BACKFILL_VERSION, SPAN_LABEL_MAX,
    SpanBackfill, SpanEnd, SpanLane, SpanPage, SpanStep, SpanTaskState, StoreError, StoreResult,
    TaskSpan, WaitKind, cap_chars, ci_step, fit_to_recorded, pr_head_ref, pr_ref_prefix, ref_head,
    replay_task_events, same_commit, short_sha, span_follows, span_kind, stage_label,
    task_span_steps,
};

use super::SqliteStore;
use super::common::{ts, uuid_of};

pub(super) fn span_from(row: &SqliteRow) -> StoreResult<TaskSpan> {
    let lane: String = row.try_get("lane")?;
    Ok(TaskSpan {
        id: uuid::Uuid::parse_str(row.try_get("id")?)
            .map_err(|e| StoreError::Corrupt(format!("task span id: {e}")))?,
        task_id: uuid_of(row.try_get("task_id")?)?,
        lane: SpanLane::parse(&lane)
            .ok_or_else(|| StoreError::Corrupt(format!("task span lane {lane}")))?,
        kind: row.try_get("kind")?,
        started_at: ts::dec(row.try_get("started_at")?)?,
        ended_at: row
            .try_get::<Option<String>, _>("ended_at")?
            .as_deref()
            .map(ts::dec)
            .transpose()?,
        source_ref: row.try_get("ref")?,
        label: row.try_get("label")?,
    })
}

/// Writes `s`, unless a span with its source identity exists.
async fn insert(c: &mut SqliteConnection, in_scope: &str, s: &NewSpan<'_>) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO task_spans
             (scope_id, id, task_id, lane, kind, started_at, ended_at, ref, label)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT DO NOTHING",
    )
    .bind(in_scope)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(s.task.to_string())
    .bind(s.lane.as_str())
    .bind(s.kind)
    .bind(ts::enc(s.started_at))
    .bind(s.ended_at.map(ts::enc))
    .bind(s.source_ref)
    .bind(cap_chars(s.label, SPAN_LABEL_MAX))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Ends the open spans `e` names.
async fn close(c: &mut SqliteConnection, in_scope: &str, e: &SpanEnd<'_>) -> StoreResult<()> {
    sqlx::query(
        "UPDATE task_spans
            SET ended_at = CASE WHEN started_at > ?5 THEN started_at ELSE ?5 END,
                label = COALESCE(?8, label)
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = ?3 AND kind = ?4
            AND ended_at IS NULL
            AND (?6 IS NULL OR substr(ref, 1, length(?6)) = ?6)
            AND (?7 IS NULL OR substr(ref, 1, length(?7)) <> ?7)",
    )
    .bind(in_scope)
    .bind(e.task.to_string())
    .bind(e.lane.as_str())
    .bind(e.kind)
    .bind(ts::enc(e.at))
    .bind(e.prefix)
    .bind(e.except)
    .bind(e.label.map(|l| cap_chars(l, SPAN_LABEL_MAX)))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Opens, closes and marks `event`'s task's spans from the task row as the event leaves it
/// (`store::task_spans::task_span_steps`), and ends the spans of delegations the event
/// finished. Runs in the event's transaction, after the row was written.
pub(super) async fn follow_task_event(
    c: &mut SqliteConnection,
    in_scope: &str,
    event: &TaskEvent,
) -> StoreResult<()> {
    if !span_follows(event.kind) {
        return Ok(());
    }
    let task = event.task_id;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, waiting_kind FROM tasks WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(task.to_string())
            .fetch_optional(&mut *c)
            .await?;
    let open: Vec<(String, String)> = sqlx::query_as(
        "SELECT lane, kind FROM task_spans
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'agent' AND ended_at IS NULL",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_all(&mut *c)
    .await?;
    let open: Vec<(SpanLane, String)> = open
        .into_iter()
        .filter_map(|(l, k)| SpanLane::parse(&l).map(|l| (l, k)))
        .collect();
    let state = row.as_ref().map(|(s, w)| SpanTaskState {
        status: s,
        waiting_kind: w.as_deref(),
    });
    for step in task_span_steps(event, state, &open) {
        match step {
            SpanStep::Point {
                lane,
                kind,
                source_ref,
                label,
            } => {
                let span = NewSpan {
                    task,
                    lane,
                    kind: &kind,
                    source_ref: Some(&source_ref),
                    label: &label,
                    started_at: event.at,
                    ended_at: Some(event.at),
                };
                insert(c, in_scope, &span).await?
            }
            SpanStep::Open {
                lane,
                kind,
                source_ref,
                label,
            } => {
                let span = NewSpan {
                    task,
                    lane,
                    kind,
                    source_ref: Some(&source_ref),
                    label: &label,
                    started_at: event.at,
                    ended_at: None,
                };
                insert(c, in_scope, &span).await?
            }
            SpanStep::Close { lane, kind } => {
                let end = SpanEnd {
                    task,
                    lane,
                    kind,
                    prefix: None,
                    except: None,
                    at: event.at,
                    label: None,
                };
                close(c, in_scope, &end).await?
            }
        }
    }
    // `insert_event` ends the task's delegations when it is done or cancelled.
    sqlx::query(
        "UPDATE task_spans
            SET ended_at = (SELECT d.finished_at FROM delegations d
                             WHERE d.scope_id = ?1 AND d.id = task_spans.ref)
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'delegation' AND ended_at IS NULL",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Mirrors `task`'s `kind` wait episodes to `owner` spans keyed by the wait's id: the open
/// one is written, an ended one gets its end. Runs after each `delivery_waits` write.
pub(super) async fn mirror_waits(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    kind: WaitKind,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO task_spans (scope_id, id, task_id, lane, kind, started_at, ref, label)
         SELECT ?1, ?2, task_id, 'owner', kind, started_at, id, ?5
           FROM delivery_waits
          WHERE scope_id = ?1 AND task_id = ?3 AND kind = ?4 AND ended_at IS NULL
         ON CONFLICT DO NOTHING",
    )
    .bind(in_scope)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(task.to_string())
    .bind(kind.as_str())
    .bind(kind.label())
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE task_spans
            SET ended_at = (SELECT w.ended_at FROM delivery_waits w
                             WHERE w.scope_id = ?1 AND w.id = task_spans.ref)
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'owner' AND kind = ?3
            AND ended_at IS NULL
            AND EXISTS (SELECT 1 FROM delivery_waits w
                         WHERE w.scope_id = ?1 AND w.id = task_spans.ref
                           AND w.ended_at IS NOT NULL)",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(kind.as_str())
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Writes delegation `id`'s span when it is linked to a task (from its start; only when
/// `create`), and keeps its end at the delegation's `finished_at`. Runs after each write to
/// the delegation. Only a write that links the task creates it: on Postgres the span's
/// foreign key locks the task row, which an activity report must not wait on while it
/// holds the delegation's row (a task transition takes them the other way round).
pub(super) async fn sync_delegation(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: DelegationId,
    create: bool,
) -> StoreResult<()> {
    let row: Option<(Option<String>, String, Option<String>, String)> = sqlx::query_as(
        "SELECT task_id, created_at, finished_at, description FROM delegations
          WHERE scope_id = ?1 AND id = ?2",
    )
    .bind(in_scope)
    .bind(id.to_string())
    .fetch_optional(&mut *c)
    .await?;
    let Some((Some(task), created, finished, description)) = row else {
        return Ok(());
    };
    let task = uuid_of(&task)?;
    let id = id.to_string();
    if create {
        insert(
            c,
            in_scope,
            &NewSpan {
                task,
                lane: SpanLane::Delegation,
                kind: span_kind::SUBAGENT,
                source_ref: Some(&id),
                label: &description,
                started_at: ts::dec(&created)?,
                ended_at: None,
            },
        )
        .await?;
    }
    sqlx::query(
        "UPDATE task_spans SET ended_at = ?4
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'delegation' AND ref = ?3
            AND ended_at IS NOT ?4",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(&id)
    .bind(finished)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Marks `task`'s first arrival at delivery stage `stage` (written once per stage).
pub(super) async fn stage_reached(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    stage: &str,
    at: OffsetDateTime,
) -> StoreResult<()> {
    let label = stage_label(stage);
    let span = NewSpan {
        task,
        lane: SpanLane::Delivery,
        kind: stage,
        source_ref: Some(stage),
        label: &label,
        started_at: at,
        ended_at: Some(at),
    };
    insert(c, in_scope, &span).await
}

/// Records a new head `head` of PR `repo`#`number` on `task` as a push, and ends the PR's
/// open CI episodes and review rounds of other heads.
pub(super) async fn observe_push(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    (repo, number, head): (&str, i64, &str),
    at: OffsetDateTime,
) -> StoreResult<()> {
    let key = pr_head_ref(repo, number, head);
    let label = format!("Pushed {} to #{number}", short_sha(head));
    insert(
        c,
        in_scope,
        &NewSpan {
            task,
            lane: SpanLane::Push,
            kind: span_kind::PUSH,
            source_ref: Some(&key),
            label: &label,
            started_at: at,
            ended_at: Some(at),
        },
    )
    .await?;
    let prefix = pr_ref_prefix(repo, number);
    let keep = format!("{key}#");
    for (lane, kind) in [
        (SpanLane::Ci, span_kind::CI_EPISODE),
        (SpanLane::Review, span_kind::ROUND),
    ] {
        let end = SpanEnd {
            task,
            lane,
            kind,
            prefix: Some(&prefix),
            except: Some(&keep),
            at,
            label: Some("Superseded by a push"),
        };
        close(c, in_scope, &end).await?;
    }
    Ok(())
}

/// Follows a CI change of PR `repo`#`number` at `head` to `state` (`store::ci_step`): an
/// episode opens on running checks and ends when they settle; an older head's ends.
pub(super) async fn observe_ci(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    (repo, number, head): (&str, i64, &str),
    state: &str,
    at: OffsetDateTime,
) -> StoreResult<()> {
    let prefix = pr_ref_prefix(repo, number);
    let mine = format!("{}#", pr_head_ref(repo, number, head));
    let mut end = SpanEnd {
        task,
        lane: SpanLane::Ci,
        kind: span_kind::CI_EPISODE,
        prefix: Some(&prefix),
        except: Some(&mine),
        at,
        label: Some("Superseded by a push"),
    };
    close(c, in_scope, &end).await?;
    match ci_step(state) {
        CiStep::Open => {
            let open: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_spans
                                 WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'ci'
                                   AND ended_at IS NULL AND substr(ref, 1, length(?3)) = ?3)",
            )
            .bind(in_scope)
            .bind(task.to_string())
            .bind(&mine)
            .fetch_one(&mut *c)
            .await?;
            if !open {
                let key = format!("{mine}{}", uuid::Uuid::now_v7());
                let label = format!("CI on {}", short_sha(head));
                let span = NewSpan {
                    task,
                    lane: SpanLane::Ci,
                    kind: span_kind::CI_EPISODE,
                    source_ref: Some(&key),
                    label: &label,
                    started_at: at,
                    ended_at: None,
                };
                insert(c, in_scope, &span).await?;
            }
        }
        CiStep::Close(label) => {
            end.prefix = Some(&mine);
            end.except = None;
            end.label = Some(label);
            close(c, in_scope, &end).await?;
        }
    }
    Ok(())
}

/// Opens review round `rounds` on `head` of PR `repo`#`number`, ending the PR's open round
/// (a replacement request, or one of an older head).
pub(super) async fn review_requested(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    (repo, number, head): (&str, i64, &str),
    rounds: i64,
    at: OffsetDateTime,
) -> StoreResult<()> {
    let prefix = pr_ref_prefix(repo, number);
    let end = SpanEnd {
        task,
        lane: SpanLane::Review,
        kind: span_kind::ROUND,
        prefix: Some(&prefix),
        except: None,
        at,
        label: Some("Replaced by a new request"),
    };
    close(c, in_scope, &end).await?;
    // Each request is its own round: a replacement or a retried post keeps the count.
    let key = format!(
        "{}#{rounds}#{}",
        pr_head_ref(repo, number, head),
        Uuid::now_v7()
    );
    let label = format!("Review round {rounds} on {}", short_sha(head));
    let span = NewSpan {
        task,
        lane: SpanLane::Review,
        kind: span_kind::ROUND,
        source_ref: Some(&key),
        label: &label,
        started_at: at,
        ended_at: None,
    };
    insert(c, in_scope, &span).await
}

/// Ends the open review round on `head` of PR `repo`#`number`: its request was never posted.
pub(super) async fn review_unrequested(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    (repo, number, head): (&str, i64, &str),
    at: OffsetDateTime,
) -> StoreResult<()> {
    let mine = format!("{}#", pr_head_ref(repo, number, head));
    let end = SpanEnd {
        task,
        lane: SpanLane::Review,
        kind: span_kind::ROUND,
        prefix: Some(&mine),
        except: None,
        at,
        label: Some("Request not posted"),
    };
    close(c, in_scope, &end).await
}

/// Ends the open review rounds of PR `repo`#`number` whose head is among `commits` (the
/// commits a review read says were reviewed).
pub(super) async fn reviews_seen(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    (repo, number): (&str, i64),
    commits: &[String],
    at: OffsetDateTime,
) -> StoreResult<()> {
    if commits.is_empty() {
        return Ok(());
    }
    let prefix = pr_ref_prefix(repo, number);
    let open: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, ref FROM task_spans
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = 'review' AND ended_at IS NULL
            AND substr(ref, 1, length(?3)) = ?3",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(&prefix)
    .fetch_all(&mut *c)
    .await?;
    for (id, key) in open {
        let reviewed = ref_head(&key, &prefix)
            .is_some_and(|head| commits.iter().any(|c| same_commit(c, head)));
        if reviewed {
            sqlx::query(
                "UPDATE task_spans
                    SET ended_at = CASE WHEN started_at > ?3 THEN started_at ELSE ?3 END,
                        label = label || ': reviewed'
                  WHERE scope_id = ?1 AND id = ?2 AND ended_at IS NULL",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(ts::enc(at))
            .execute(&mut *c)
            .await?;
        }
    }
    Ok(())
}

/// Ends the open span `s` names at its source's end (a source end the span missed).
async fn end_open(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    s: &RebuiltSpan,
) -> StoreResult<()> {
    let Some(end) = s.ended_at else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE task_spans SET ended_at = ?6
          WHERE scope_id = ?1 AND task_id = ?2 AND lane = ?3 AND kind = ?4 AND ref = ?5
            AND ended_at IS NULL",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(s.lane.as_str())
    .bind(&s.kind)
    .bind(&s.source_ref)
    .bind(ts::enc(end))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Rebuilds `task`'s spans from its history (see `Store::backfill_task_spans`). The write
/// transaction is the database's single writer, so no live writer (a task transition, a
/// delegation report, a wait) interleaves between its reads and its writes.
async fn backfill_task(c: &mut SqliteConnection, in_scope: &str, task: TaskId) -> StoreResult<()> {
    let id = task.to_string();
    let row: Option<(String, Option<String>, String, bool)> = sqlx::query_as(
        "SELECT status, waiting_kind, updated_at, requires_plan OR plan_only FROM tasks
          WHERE scope_id = ?1 AND id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_optional(&mut *c)
    .await?;
    let Some((status, waiting, updated, plans)) = row else {
        return Ok(());
    };
    let events = sqlx::query(
        "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
           FROM task_events WHERE scope_id = ?1 AND task_id = ?2 ORDER BY created_at, id",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *c)
    .await?
    .iter()
    .map(super::tasks::event_from)
    .collect::<StoreResult<Vec<_>>>()?;
    let end = ReplayEnd {
        state: SpanTaskState {
            status: &status,
            waiting_kind: waiting.as_deref(),
        },
        updated_at: ts::dec(&updated)?,
        plans,
    };
    let recorded = sqlx::query(
        "SELECT id, task_id, lane, kind, started_at, ended_at, ref, label
           FROM task_spans WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *c)
    .await?
    .iter()
    .map(span_from)
    .collect::<StoreResult<Vec<_>>>()?;
    for s in fit_to_recorded(replay_task_events(&events, Some(end)), &recorded) {
        insert(c, in_scope, &s.as_new(task)).await?;
    }
    let mut sourced = Vec::new();
    let waits: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, started_at, ended_at FROM delivery_waits
          WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *c)
    .await?;
    for (wid, kind, started, ended) in waits {
        let kind = WaitKind::parse(&kind)
            .ok_or_else(|| StoreError::Corrupt(format!("delivery wait kind {kind}")))?;
        let ended = ended.as_deref().map(ts::dec).transpose()?;
        sourced.push(RebuiltSpan::wait(&wid, kind, ts::dec(&started)?, ended));
    }
    let delegations: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, description, created_at, finished_at FROM delegations
          WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *c)
    .await?;
    for (did, description, started, ended) in delegations {
        let ended = ended.as_deref().map(ts::dec).transpose()?;
        sourced.push(RebuiltSpan::delegation(
            &did,
            &description,
            ts::dec(&started)?,
            ended,
        ));
    }
    let stages: Vec<(String, String)> = sqlx::query_as(
        "SELECT stage, reached_at FROM task_stages WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *c)
    .await?;
    for (stage, at) in stages {
        sourced.push(RebuiltSpan::stage(&stage, ts::dec(&at)?));
    }
    for s in &sourced {
        insert(c, in_scope, &s.as_new(task)).await?;
        end_open(c, in_scope, task, s).await?;
    }
    Ok(())
}

impl SqliteStore {
    pub(super) async fn backfill_task_spans(
        &self,
        limit: u32,
        now: OffsetDateTime,
    ) -> StoreResult<SpanBackfill> {
        let in_scope = self.db.scope();
        let batch = {
            let mut c = self.db.read().await?;
            let state: Option<(i64, Option<String>)> = sqlx::query_as(
                "SELECT version, cursor FROM rollup_state WHERE scope_id = ?1 AND domain = ?2",
            )
            .bind(in_scope)
            .bind(SPAN_BACKFILL)
            .fetch_optional(&mut *c)
            .await?;
            let after = match state {
                Some((SPAN_BACKFILL_VERSION, None)) => {
                    return Ok(SpanBackfill {
                        tasks: 0,
                        done: true,
                    });
                }
                Some((SPAN_BACKFILL_VERSION, cursor)) => cursor,
                _ => None,
            };
            let mut batch: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, created_at FROM tasks
                  WHERE scope_id = ?1 AND (?2 IS NULL OR created_at > ?2)
                  ORDER BY created_at, id LIMIT ?3",
            )
            .bind(in_scope)
            .bind(&after)
            .bind(i64::from(limit))
            .fetch_all(&mut *c)
            .await?;
            // The cursor is a time: the last task's ties join this batch.
            if let Some((last_id, last_at)) = batch.last().cloned() {
                let ties: Vec<(String, String)> = sqlx::query_as(
                    "SELECT id, created_at FROM tasks
                      WHERE scope_id = ?1 AND created_at = ?2 AND id > ?3 ORDER BY id",
                )
                .bind(in_scope)
                .bind(&last_at)
                .bind(&last_id)
                .fetch_all(&mut *c)
                .await?;
                batch.extend(ties);
            }
            batch
        };
        for (id, _) in &batch {
            let mut tx = self.db.write().await?;
            backfill_task(&mut tx, in_scope, uuid_of(id)?).await?;
            tx.commit().await?;
        }
        let done = batch.len() < limit as usize;
        let cursor = if done {
            None
        } else {
            batch.last().map(|(_, at)| at.clone())
        };
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (scope_id, domain) DO UPDATE SET
                 version = excluded.version, cursor = excluded.cursor,
                 rebuilt_at = excluded.rebuilt_at",
        )
        .bind(in_scope)
        .bind(SPAN_BACKFILL)
        .bind(SPAN_BACKFILL_VERSION)
        .bind(cursor)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SpanBackfill {
            tasks: batch.len() as u64,
            done,
        })
    }

    pub(super) async fn task_spans(&self, task: TaskId) -> StoreResult<Vec<TaskSpan>> {
        let rows = sqlx::query(
            "SELECT id, task_id, lane, kind, started_at, ended_at, ref, label
               FROM task_spans WHERE scope_id = ?1 AND task_id = ?2
              ORDER BY started_at, id",
        )
        .bind(self.db.scope())
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(span_from).collect()
    }

    pub(super) async fn task_spans_page(&self, q: &SpanPage<'_>) -> StoreResult<Vec<TaskSpan>> {
        let lanes = (!q.lanes.is_empty()).then(|| {
            serde_json::to_string(&q.lanes.iter().map(|l| l.as_str()).collect::<Vec<_>>())
                .expect("lanes encode")
        });
        let rows = sqlx::query(
            "SELECT id, task_id, lane, kind, started_at, ended_at, ref, label
               FROM task_spans
              WHERE scope_id = ?1 AND task_id IN (SELECT value FROM json_each(?2))
                AND (?3 IS NULL OR lane IN (SELECT value FROM json_each(?3)))
                AND (?4 IS NULL OR ended_at IS NULL OR ended_at >= ?4)
                AND (?5 IS NULL OR started_at <= ?5)
                AND (?6 IS NULL OR started_at < ?6 OR (started_at = ?6 AND id < ?7))
              ORDER BY started_at DESC, id DESC
              LIMIT ?8",
        )
        .bind(self.db.scope())
        .bind(super::tasks::listed(q.tasks))
        .bind(lanes)
        .bind(q.since.map(ts::enc))
        .bind(q.until.map(ts::enc))
        .bind(q.before.map(|(at, _)| ts::enc(at)))
        .bind(q.before.map(|(_, id)| id.to_string()))
        .bind(i64::from(q.limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(span_from).collect()
    }
}
