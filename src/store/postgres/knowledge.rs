//! The findings board (`store::knowledge` holds the rules).

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{AgentId, FindingId};
use crate::store::knowledge::{
    brings_back, embedding_bytes, embedding_of, fold_previous, query_terms, search_text,
    status_step, supersedes, unchanged,
};
use crate::store::{
    Finding, FindingAction, FindingEmbeddingWrite, FindingEvent, FindingEventKind, FindingFilter,
    FindingKind, FindingStatus, FindingStatusChange, NewProjectFinding, PostedFinding, StoreError,
    StoreResult, fold_key, normalise_path,
};

use super::PostgresStore;
use super::common::{begin, live_agent, live_project, scope_lock};

/// Serialises guarded posts with forgets, per scope ("axlk"), so a forget never commits
/// between a post's re-add check and its write. Taken right after `begin`, before any row.
const FORGET_LOCK: i32 = 0x6178_6c6b;

/// Every column but `body` (`body!` or `list_body!` follows), the body's size and the
/// version (1 plus the folds), of `project_findings f`.
macro_rules! cols {
    () => {
        "f.id, f.project_id, f.kind, f.title, f.evidence, f.paths, f.symbol, f.fold_key, \
         f.task_id, f.tags, f.status, f.superseded_by, f.pinned, f.author_agent_id, \
         f.created_at, f.updated_at, f.embedding, f.embedding_model, f.embedding_dim, \
         octet_length(f.body)::bigint AS bytes, \
         (SELECT COUNT(*) FROM project_finding_events e \
           WHERE e.finding_id = f.id AND e.event IN ('posted', 'folded')) AS version, "
    };
}

macro_rules! body {
    () => {
        "f.body"
    };
}

/// A list never reads a doc's body (up to 64 KB each): it comes back empty.
macro_rules! list_body {
    () => {
        "CASE WHEN f.kind = 'doc' THEN '' ELSE f.body END AS body"
    };
}

fn json_list(row: &PgRow, col: &str) -> StoreResult<Vec<String>> {
    let v: Value = row.try_get(col)?;
    serde_json::from_value(v).map_err(|e| StoreError::Corrupt(format!("finding {col}: {e}")))
}

fn finding(row: &PgRow) -> StoreResult<Finding> {
    Ok(Finding {
        id: row.try_get::<Uuid, _>("id")?.into(),
        project: row.try_get::<Uuid, _>("project_id")?.into(),
        kind: FindingKind::parse(row.try_get("kind")?)?,
        title: row.try_get("title")?,
        body: row.try_get("body")?,
        evidence: row.try_get("evidence")?,
        paths: json_list(row, "paths")?,
        symbol: row.try_get("symbol")?,
        fold_key: row.try_get("fold_key")?,
        task: row.try_get::<Option<Uuid>, _>("task_id")?.map(Into::into),
        tags: json_list(row, "tags")?,
        status: FindingStatus::parse(row.try_get("status")?)?,
        superseded_by: row
            .try_get::<Option<Uuid>, _>("superseded_by")?
            .map(Into::into),
        pinned: row.try_get("pinned")?,
        author: row
            .try_get::<Option<Uuid>, _>("author_agent_id")?
            .map(Into::into),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        embedding: embedding_of(
            row.try_get("embedding")?,
            row.try_get("embedding_model")?,
            row.try_get::<Option<i32>, _>("embedding_dim")?
                .map(i64::from),
        )?,
        version: row.try_get("version")?,
        bytes: row.try_get("bytes")?,
    })
}

async fn read(c: &mut PgConnection, id: Uuid) -> StoreResult<Option<Finding>> {
    sqlx::query(concat!(
        "SELECT ",
        cols!(),
        body!(),
        " FROM project_findings f WHERE f.id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(finding)
    .transpose()
}

async fn event(
    c: &mut PgConnection,
    id: Uuid,
    kind: FindingEventKind,
    previous: Option<&Value>,
    agent: Option<AgentId>,
    at: OffsetDateTime,
) -> StoreResult<()> {
    // The row's update (or insert) earlier in this transaction holds its lock, so no other
    // writer takes the same `seq`.
    sqlx::query(
        "INSERT INTO project_finding_events (finding_id, seq, event, previous, agent_id, at)
         SELECT $1, COALESCE(MAX(seq), 0) + 1, $2, $3, $4, $5
           FROM project_finding_events WHERE finding_id = $1",
    )
    .bind(id)
    .bind(kind.as_str())
    .bind(previous)
    .bind(agent.map(|a| a.as_uuid()))
    .bind(at)
    .execute(&mut *c)
    .await?;
    Ok(())
}

fn json(v: &[String]) -> Value {
    Value::from(v.to_vec())
}

impl PostgresStore {
    pub(super) async fn post_finding(
        &self,
        f: &NewProjectFinding<'_>,
    ) -> StoreResult<PostedFinding> {
        let paths: Vec<String> = f.paths.iter().map(|p| normalise_path(p)).collect();
        let fold = fold_key(f.kind, &paths, f.symbol);
        let mut tx = begin(&self.db).await?;
        if f.guard_since.is_some() {
            scope_lock(&mut tx, FORGET_LOCK).await?;
        }
        let project = live_project(&mut tx, f.project).await?.as_uuid();
        let author = match f.author {
            Some(a) => Some(live_agent(&mut tx, a).await?),
            None => None,
        };
        if let Some(since) = f.guard_since {
            let rows = sqlx::query(
                "SELECT f.id, f.title, f.fold_key, MAX(e.at) AS at
                   FROM project_findings f
                   JOIN project_finding_events e ON e.finding_id = f.id
                  WHERE f.kind = $2 AND f.status = 'archived'
                    AND (f.project_id = $1 OR f.project_id IN
                         (SELECT id FROM projects WHERE merged_into = $1))
                    AND e.event = 'archived' AND e.previous ->> 'forgotten' = 'true'
                    AND e.at > $3
                  GROUP BY f.id, f.title, f.fold_key
                  ORDER BY at DESC",
            )
            .bind(project)
            .bind(f.kind.as_str())
            .bind(since)
            .fetch_all(&mut *tx)
            .await?;
            for r in &rows {
                let (id, title, key): (Uuid, String, Option<String>) = (
                    r.try_get("id")?,
                    r.try_get("title")?,
                    r.try_get("fold_key")?,
                );
                if brings_back(f, fold.as_deref(), &title, key.as_deref()) {
                    let finding = read(&mut tx, id)
                        .await?
                        .ok_or_else(|| StoreError::Corrupt(format!("finding {id} vanished")))?;
                    return Ok(PostedFinding {
                        finding,
                        folded: false,
                        superseded: vec![],
                        unchanged: false,
                        forgotten_at: Some(r.try_get("at")?),
                    });
                }
            }
        }
        let task = f.task.map(|t| t.as_uuid());
        let search = search_text(f.title, f.body);
        // Fold into the open row, or insert one. A concurrent post with the same fold key
        // makes the insert do nothing (the open-fold unique index), once that post commits;
        // the next round then sees its row and folds into it.
        let mut folded = false;
        let mut id = None;
        for _ in 0..3 {
            let open: Option<Uuid> = match &fold {
                Some(key) => {
                    sqlx::query_scalar(
                        "SELECT id FROM project_findings
                          WHERE kind = $2 AND fold_key = $3 AND status = 'open'
                            AND (project_id = $1 OR project_id IN
                                 (SELECT id FROM projects WHERE merged_into = $1))
                          ORDER BY updated_at DESC LIMIT 1
                            FOR UPDATE",
                    )
                    .bind(project)
                    .bind(f.kind.as_str())
                    .bind(key)
                    .fetch_optional(&mut *tx)
                    .await?
                }
                None => None,
            };
            if let Some(open) = open {
                let Some(before) = read(&mut tx, open).await? else {
                    continue;
                };
                if unchanged(f, &before) {
                    return Ok(PostedFinding {
                        finding: before,
                        folded: false,
                        superseded: vec![],
                        unchanged: true,
                        forgotten_at: None,
                    });
                }
                let done = sqlx::query(
                    "UPDATE project_findings
                        SET title = $2, body = $3, evidence = $4, paths = $5, symbol = $6,
                            task_id = COALESCE($7, task_id), tags = $8, updated_at = $9,
                            search = $10, embedding = NULL, embedding_model = NULL,
                            embedding_dim = NULL
                      WHERE id = $1 AND status = 'open'",
                )
                .bind(open)
                .bind(f.title)
                .bind(f.body)
                .bind(f.evidence)
                .bind(json(&paths))
                .bind(f.symbol.map(str::trim))
                .bind(task)
                .bind(json(f.tags))
                .bind(f.now)
                .bind(&search)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if done == 0 {
                    continue;
                }
                let prev = fold_previous(&before);
                event(
                    &mut tx,
                    open,
                    FindingEventKind::Folded,
                    Some(&prev),
                    author,
                    f.now,
                )
                .await?;
                folded = true;
                id = Some(open);
                break;
            }
            let new = f.id.as_uuid();
            let done = sqlx::query(
                "INSERT INTO project_findings
                        (id, project_id, kind, title, body, evidence, paths, symbol, fold_key,
                         task_id, tags, status, pinned, author_agent_id, created_at, updated_at,
                         search)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'open', false, $12, $13,
                         $13, $14)
                 ON CONFLICT DO NOTHING",
            )
            .bind(new)
            .bind(project)
            .bind(f.kind.as_str())
            .bind(f.title)
            .bind(f.body)
            .bind(f.evidence)
            .bind(json(&paths))
            .bind(f.symbol.map(str::trim))
            .bind(&fold)
            .bind(task)
            .bind(json(f.tags))
            .bind(author.map(|a| a.as_uuid()))
            .bind(f.now)
            .bind(&search)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if done > 0 {
                event(&mut tx, new, FindingEventKind::Posted, None, author, f.now).await?;
                id = Some(new);
                break;
            }
        }
        let id = id.ok_or_else(|| {
            StoreError::Corrupt("finding fold: the open row kept changing".into())
        })?;
        let mut superseded = Vec::new();
        for kind in supersedes(f.kind) {
            let Some(key) = &fold else { break };
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "UPDATE project_findings SET status = 'superseded', superseded_by = $4
                  WHERE kind = $2 AND fold_key = $3 AND status = 'open' AND id <> $4
                    AND (project_id = $1 OR project_id IN
                         (SELECT id FROM projects WHERE merged_into = $1))
                 RETURNING id",
            )
            .bind(project)
            .bind(kind.as_str())
            .bind(key)
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
            let prev = serde_json::json!({ "status": "open" });
            for s in ids {
                event(
                    &mut tx,
                    s,
                    FindingEventKind::Superseded,
                    Some(&prev),
                    author,
                    f.now,
                )
                .await?;
                superseded.push(s.into());
            }
        }
        let finding = read(&mut tx, id)
            .await?
            .ok_or_else(|| StoreError::Corrupt(format!("finding {id} vanished")))?;
        tx.commit().await?;
        Ok(PostedFinding {
            finding,
            folded,
            superseded,
            unchanged: false,
            forgotten_at: None,
        })
    }

    pub(super) async fn list_findings(&self, q: &FindingFilter<'_>) -> StoreResult<Vec<Finding>> {
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, q.project).await?;
        let paths: Vec<String> = q.paths.iter().map(|p| normalise_path(p)).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            list_body!(),
            " FROM project_findings f
              WHERE (project_id = $1 OR project_id IN
                     (SELECT id FROM projects WHERE merged_into = $1))
                AND ($2::text IS NULL OR kind = $2)
                AND ($2::text IS NOT NULL OR NOT $10 OR kind <> 'doc')
                AND ($11::text IS NULL OR fold_key = $11)
                AND (status = $3 OR ($3::text IS NULL AND ($4 OR status = 'open')))
                AND ($5::uuid IS NULL OR task_id = $5)
                AND (cardinality($6::text[]) = 0 OR f.tags ?| $6::text[])
                AND (cardinality($7::text[]) = 0 OR EXISTS
                     (SELECT 1 FROM jsonb_array_elements_text(f.paths) p, unnest($7::text[]) w
                       WHERE starts_with(p, w)))
                AND NOT EXISTS (SELECT 1 FROM unnest($8::text[]) w
                                 WHERE strpos(f.search, w) = 0)
              ORDER BY pinned DESC, updated_at DESC, id DESC
              LIMIT $9"
        ))
        .bind(project.as_uuid())
        .bind(q.kind.map(FindingKind::as_str))
        .bind(q.status.map(FindingStatus::as_str))
        .bind(q.include_closed)
        .bind(q.task.map(|t| t.as_uuid()))
        .bind(q.tags)
        .bind(&paths)
        .bind(query_terms(q.query))
        .bind(i64::from(q.limit))
        .bind(q.no_docs)
        .bind(q.fold_key)
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(finding).collect()
    }

    pub(super) async fn get_finding(
        &self,
        id: FindingId,
    ) -> StoreResult<Option<(Finding, Vec<FindingEvent>)>> {
        let mut c = self.db.read().await?;
        let Some(f) = read(&mut c, id.as_uuid()).await? else {
            return Ok(None);
        };
        let rows = sqlx::query(
            "SELECT seq, event, previous, agent_id, at FROM project_finding_events
              WHERE finding_id = $1 ORDER BY seq",
        )
        .bind(id.as_uuid())
        .fetch_all(&mut *c)
        .await?;
        let events = rows
            .iter()
            .map(|r| {
                Ok(FindingEvent {
                    seq: i64::from(r.try_get::<i32, _>("seq")?),
                    event: FindingEventKind::parse(r.try_get("event")?)?,
                    previous: r.try_get("previous")?,
                    agent: r.try_get::<Option<Uuid>, _>("agent_id")?.map(Into::into),
                    at: r.try_get("at")?,
                })
            })
            .collect::<StoreResult<_>>()?;
        Ok(Some((f, events)))
    }

    pub(super) async fn set_finding_status(
        &self,
        c: &FindingStatusChange<'_>,
    ) -> StoreResult<bool> {
        let id = c.id.as_uuid();
        let mut tx = begin(&self.db).await?;
        if c.action == FindingAction::Forget {
            scope_lock(&mut tx, FORGET_LOCK).await?;
        }
        let Some(cur) = read(&mut tx, id).await? else {
            return Ok(false);
        };
        let Some((status, pinned, kind, prev)) =
            status_step(c.action, cur.status, cur.pinned, c.reason)
        else {
            return Ok(false);
        };
        let agent = match c.agent {
            Some(a) => Some(live_agent(&mut tx, a).await?),
            None => None,
        };
        // Guarded on the state read: a concurrent step that got there first wins alone.
        let done = sqlx::query(
            "UPDATE project_findings SET status = $4, pinned = $5
              WHERE id = $1 AND status = $2 AND pinned = $3",
        )
        .bind(id)
        .bind(cur.status.as_str())
        .bind(cur.pinned)
        .bind(status.as_str())
        .bind(pinned)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if done == 0 {
            return Ok(false);
        }
        event(&mut tx, id, kind, Some(&prev), agent, c.now).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn set_finding_embedding(
        &self,
        w: &FindingEmbeddingWrite<'_>,
    ) -> StoreResult<bool> {
        let dim = i32::try_from(w.vector.len())
            .map_err(|_| StoreError::Corrupt("finding embedding too long".into()))?;
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE project_findings
                SET embedding = $3, embedding_model = $4, embedding_dim = $5
              WHERE id = $1 AND title = $2 AND body = $6",
        )
        .bind(w.id.as_uuid())
        .bind(w.title)
        .bind(embedding_bytes(w.vector))
        .bind(w.model)
        .bind(dim)
        .bind(w.body)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done > 0)
    }

    pub(super) async fn list_findings_needing_embedding(
        &self,
        model: &str,
        limit: u32,
    ) -> StoreResult<Vec<Finding>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            body!(),
            " FROM project_findings f
              WHERE status <> 'archived'
                AND (embedding_model IS NULL OR embedding_model <> $1)
              ORDER BY updated_at, id
              LIMIT $2"
        ))
        .bind(model)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(finding).collect()
    }
}
