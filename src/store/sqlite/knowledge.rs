//! The findings board (`store::knowledge` holds the rules).

use serde_json::Value;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{AgentId, FindingId};
use crate::store::knowledge::{
    brings_back, embedding_bytes, embedding_of, fold_previous, query_terms, search_text,
    status_step, supersedes, unchanged,
};
use crate::store::{
    Finding, FindingEmbeddingWrite, FindingEvent, FindingEventKind, FindingFilter, FindingKind,
    FindingStatus, FindingStatusChange, NewProjectFinding, PostedFinding, StoreError, StoreResult,
    fold_key, normalise_path,
};

use super::SqliteStore;
use super::common::{live_agent, live_project, opt_uuid, ts, uuid_of};

/// Every column but `body` (`body!` or `list_body!` follows), the body's size and the
/// version (1 plus the folds), of `project_findings f`.
macro_rules! cols {
    () => {
        "f.id, f.project_id, f.kind, f.title, f.evidence, f.paths, f.symbol, f.fold_key, \
         f.task_id, f.tags, f.status, f.superseded_by, f.pinned, f.author_agent_id, \
         f.created_at, f.updated_at, f.embedding, f.embedding_model, f.embedding_dim, \
         octet_length(f.body) AS bytes, \
         (SELECT COUNT(*) FROM project_finding_events e \
           WHERE e.scope_id = ?1 AND e.finding_id = f.id \
             AND e.event IN ('posted', 'folded')) AS version, "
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

fn json_list(row: &SqliteRow, col: &str) -> StoreResult<Vec<String>> {
    let v: String = row.try_get(col)?;
    serde_json::from_str(&v).map_err(|e| StoreError::Corrupt(format!("finding {col}: {e}")))
}

fn finding(row: &SqliteRow) -> StoreResult<Finding> {
    let id: String = row.try_get("id")?;
    let project: String = row.try_get("project_id")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    Ok(Finding {
        id: uuid_of(&id)?,
        project: uuid_of(&project)?,
        kind: FindingKind::parse(row.try_get("kind")?)?,
        title: row.try_get("title")?,
        body: row.try_get("body")?,
        evidence: row.try_get("evidence")?,
        paths: json_list(row, "paths")?,
        symbol: row.try_get("symbol")?,
        fold_key: row.try_get("fold_key")?,
        task: opt_uuid(row, "task_id")?,
        tags: json_list(row, "tags")?,
        status: FindingStatus::parse(row.try_get("status")?)?,
        superseded_by: opt_uuid(row, "superseded_by")?,
        pinned: row.try_get("pinned")?,
        author: opt_uuid(row, "author_agent_id")?,
        created_at: ts::dec(&created)?,
        updated_at: ts::dec(&updated)?,
        embedding: embedding_of(
            row.try_get("embedding")?,
            row.try_get("embedding_model")?,
            row.try_get("embedding_dim")?,
        )?,
        version: row.try_get("version")?,
        bytes: row.try_get("bytes")?,
    })
}

async fn read(c: &mut SqliteConnection, in_scope: &str, id: &str) -> StoreResult<Option<Finding>> {
    sqlx::query(concat!(
        "SELECT ",
        cols!(),
        body!(),
        " FROM project_findings f WHERE f.scope_id = ?1 AND f.id = ?2"
    ))
    .bind(in_scope)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(finding)
    .transpose()
}

async fn event(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: &str,
    kind: FindingEventKind,
    previous: Option<&Value>,
    agent: Option<AgentId>,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_finding_events
                (scope_id, finding_id, seq, event, previous, agent_id, at)
         SELECT ?1, ?2, COALESCE(MAX(seq), 0) + 1, ?3, ?4, ?5, ?6
           FROM project_finding_events WHERE scope_id = ?1 AND finding_id = ?2",
    )
    .bind(in_scope)
    .bind(id)
    .bind(kind.as_str())
    .bind(previous.map(Value::to_string))
    .bind(agent.map(|a| a.to_string()))
    .bind(ts::enc(at))
    .execute(&mut *c)
    .await?;
    Ok(())
}

fn json_text(v: &[String]) -> String {
    serde_json::to_string(v).expect("strings serialise")
}

impl SqliteStore {
    pub(super) async fn post_finding(
        &self,
        f: &NewProjectFinding<'_>,
    ) -> StoreResult<PostedFinding> {
        let in_scope = self.db.scope();
        let paths: Vec<String> = f.paths.iter().map(|p| normalise_path(p)).collect();
        let fold = fold_key(f.kind, &paths, f.symbol);
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, f.project)
            .await?
            .to_string();
        let author = match f.author {
            Some(a) => Some(live_agent(&mut tx, in_scope, a).await?),
            None => None,
        };
        let now = ts::enc(f.now);
        let task = f.task.map(|t| t.to_string());
        let search = search_text(f.title, f.body);
        // BEGIN IMMEDIATE holds the one write lock: no forget commits between this check and
        // the write below, and the open row read here is the one updated.
        if let Some(since) = f.guard_since {
            let rows = sqlx::query(
                "SELECT f.id, f.title, f.fold_key, MAX(e.at) AS at
                   FROM project_findings f
                   JOIN project_finding_events e ON e.scope_id = ?1 AND e.finding_id = f.id
                  WHERE f.scope_id = ?1 AND f.kind = ?3 AND f.status = 'archived'
                    AND (f.project_id = ?2 OR f.project_id IN
                         (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2))
                    AND e.event = 'archived' AND json_extract(e.previous, '$.forgotten') = 1
                    AND e.at > ?4
                  GROUP BY f.id, f.title, f.fold_key
                  ORDER BY at DESC",
            )
            .bind(in_scope)
            .bind(&project)
            .bind(f.kind.as_str())
            .bind(ts::enc(since))
            .fetch_all(&mut *tx)
            .await?;
            for r in &rows {
                let (id, title, key): (String, String, Option<String>) = (
                    r.try_get("id")?,
                    r.try_get("title")?,
                    r.try_get("fold_key")?,
                );
                if brings_back(f, fold.as_deref(), &title, key.as_deref()) {
                    let at: String = r.try_get("at")?;
                    let finding = read(&mut tx, in_scope, &id)
                        .await?
                        .ok_or_else(|| StoreError::Corrupt(format!("finding {id} vanished")))?;
                    return Ok(PostedFinding {
                        finding,
                        folded: false,
                        superseded: vec![],
                        unchanged: false,
                        forgotten_at: Some(ts::dec(&at)?),
                    });
                }
            }
        }
        let open: Option<String> = match &fold {
            Some(key) => {
                sqlx::query_scalar(
                    "SELECT id FROM project_findings
                      WHERE scope_id = ?1 AND kind = ?3 AND fold_key = ?4 AND status = 'open'
                        AND (project_id = ?2 OR project_id IN
                             (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2))
                      ORDER BY updated_at DESC LIMIT 1",
                )
                .bind(in_scope)
                .bind(&project)
                .bind(f.kind.as_str())
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?
            }
            None => None,
        };
        let id = match &open {
            Some(id) => {
                let before = read(&mut tx, in_scope, id)
                    .await?
                    .ok_or_else(|| StoreError::Corrupt(format!("finding {id} vanished")))?;
                if unchanged(f, &before) {
                    return Ok(PostedFinding {
                        finding: before,
                        folded: false,
                        superseded: vec![],
                        unchanged: true,
                        forgotten_at: None,
                    });
                }
                sqlx::query(
                    "UPDATE project_findings
                        SET title = ?3, body = ?4, evidence = ?5, paths = ?6, symbol = ?7,
                            task_id = COALESCE(?8, task_id), tags = ?9, updated_at = ?10,
                            search = ?11, embedding = NULL, embedding_model = NULL,
                            embedding_dim = NULL
                      WHERE scope_id = ?1 AND id = ?2 AND status = 'open'",
                )
                .bind(in_scope)
                .bind(id)
                .bind(f.title)
                .bind(f.body)
                .bind(f.evidence)
                .bind(json_text(&paths))
                .bind(f.symbol.map(str::trim))
                .bind(&task)
                .bind(json_text(f.tags))
                .bind(&now)
                .bind(&search)
                .execute(&mut *tx)
                .await?;
                let prev = fold_previous(&before);
                event(
                    &mut tx,
                    in_scope,
                    id,
                    FindingEventKind::Folded,
                    Some(&prev),
                    author,
                    f.now,
                )
                .await?;
                id.clone()
            }
            None => {
                let id = f.id.to_string();
                sqlx::query(
                    "INSERT INTO project_findings
                            (scope_id, id, project_id, kind, title, body, evidence, paths, symbol,
                             fold_key, task_id, tags, status, pinned, author_agent_id, created_at,
                             updated_at, search)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'open', 0, ?13,
                             ?14, ?14, ?15)",
                )
                .bind(in_scope)
                .bind(&id)
                .bind(&project)
                .bind(f.kind.as_str())
                .bind(f.title)
                .bind(f.body)
                .bind(f.evidence)
                .bind(json_text(&paths))
                .bind(f.symbol.map(str::trim))
                .bind(&fold)
                .bind(&task)
                .bind(json_text(f.tags))
                .bind(author.map(|a| a.to_string()))
                .bind(&now)
                .bind(&search)
                .execute(&mut *tx)
                .await?;
                event(
                    &mut tx,
                    in_scope,
                    &id,
                    FindingEventKind::Posted,
                    None,
                    author,
                    f.now,
                )
                .await?;
                id
            }
        };
        let mut superseded = Vec::new();
        for kind in supersedes(f.kind) {
            let Some(key) = &fold else { break };
            let ids: Vec<String> = sqlx::query_scalar(
                "UPDATE project_findings SET status = 'superseded', superseded_by = ?5
                  WHERE scope_id = ?1 AND kind = ?3 AND fold_key = ?4 AND status = 'open'
                    AND id <> ?5
                    AND (project_id = ?2 OR project_id IN
                         (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2))
                 RETURNING id",
            )
            .bind(in_scope)
            .bind(&project)
            .bind(kind.as_str())
            .bind(key)
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?;
            let prev = serde_json::json!({ "status": "open" });
            for s in ids {
                event(
                    &mut tx,
                    in_scope,
                    &s,
                    FindingEventKind::Superseded,
                    Some(&prev),
                    author,
                    f.now,
                )
                .await?;
                superseded.push(uuid_of(&s)?);
            }
        }
        let finding = read(&mut tx, in_scope, &id)
            .await?
            .ok_or_else(|| StoreError::Corrupt(format!("finding {id} vanished")))?;
        tx.commit().await?;
        Ok(PostedFinding {
            finding,
            folded: open.is_some(),
            superseded,
            unchanged: false,
            forgotten_at: None,
        })
    }

    pub(super) async fn list_findings(&self, q: &FindingFilter<'_>) -> StoreResult<Vec<Finding>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, in_scope, q.project).await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            list_body!(),
            " FROM project_findings f
              WHERE scope_id = ?1
                AND (project_id = ?2 OR project_id IN
                     (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2))
                AND (?3 IS NULL OR kind = ?3)
                AND (?3 IS NOT NULL OR NOT ?11 OR kind <> 'doc')
                AND (?12 IS NULL OR fold_key = ?12)
                AND (status = ?4 OR (?4 IS NULL AND (?5 OR status = 'open')))
                AND (?6 IS NULL OR task_id = ?6)
                AND (json_array_length(?7) = 0 OR EXISTS
                     (SELECT 1 FROM json_each(f.tags) t, json_each(?7) w WHERE t.value = w.value))
                AND (json_array_length(?8) = 0 OR EXISTS
                     (SELECT 1 FROM json_each(f.paths) p, json_each(?8) w
                       WHERE substr(p.value, 1, length(w.value)) = w.value))
                AND NOT EXISTS (SELECT 1 FROM json_each(?9) w
                                 WHERE instr(f.search, w.value) = 0)
              ORDER BY pinned DESC, updated_at DESC, id DESC
              LIMIT ?10"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .bind(q.kind.map(FindingKind::as_str))
        .bind(q.status.map(FindingStatus::as_str))
        .bind(q.include_closed)
        .bind(q.task.map(|t| t.to_string()))
        .bind(json_text(q.tags))
        .bind(json_text(
            &q.paths
                .iter()
                .map(|p| normalise_path(p))
                .collect::<Vec<_>>(),
        ))
        .bind(json_text(&query_terms(q.query)))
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
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let Some(f) = read(&mut c, in_scope, &id.to_string()).await? else {
            return Ok(None);
        };
        let rows = sqlx::query(
            "SELECT seq, event, previous, agent_id, at FROM project_finding_events
              WHERE scope_id = ?1 AND finding_id = ?2 ORDER BY seq",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_all(&mut *c)
        .await?;
        let events = rows
            .iter()
            .map(|r| {
                let previous: Option<String> = r.try_get("previous")?;
                let at: String = r.try_get("at")?;
                Ok(FindingEvent {
                    seq: r.try_get("seq")?,
                    event: FindingEventKind::parse(r.try_get("event")?)?,
                    previous: previous
                        .map(|p| serde_json::from_str(&p))
                        .transpose()
                        .map_err(|e| StoreError::Corrupt(format!("finding event: {e}")))?,
                    agent: opt_uuid(r, "agent_id")?,
                    at: ts::dec(&at)?,
                })
            })
            .collect::<StoreResult<_>>()?;
        Ok(Some((f, events)))
    }

    pub(super) async fn set_finding_status(
        &self,
        c: &FindingStatusChange<'_>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let id = c.id.to_string();
        let mut tx = self.db.write().await?;
        let Some(cur) = read(&mut tx, in_scope, &id).await? else {
            return Ok(false);
        };
        let Some((status, pinned, kind, prev)) =
            status_step(c.action, cur.status, cur.pinned, c.reason)
        else {
            return Ok(false);
        };
        let agent = match c.agent {
            Some(a) => Some(live_agent(&mut tx, in_scope, a).await?),
            None => None,
        };
        let done = sqlx::query(
            "UPDATE project_findings SET status = ?5, pinned = ?6
              WHERE scope_id = ?1 AND id = ?2 AND status = ?3 AND pinned = ?4",
        )
        .bind(in_scope)
        .bind(&id)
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
        event(&mut tx, in_scope, &id, kind, Some(&prev), agent, c.now).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn set_finding_embedding(
        &self,
        w: &FindingEmbeddingWrite<'_>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE project_findings
                SET embedding = ?4, embedding_model = ?5, embedding_dim = ?6
              WHERE scope_id = ?1 AND id = ?2 AND title = ?3 AND body = ?7",
        )
        .bind(in_scope)
        .bind(w.id.to_string())
        .bind(w.title)
        .bind(embedding_bytes(w.vector))
        .bind(w.model)
        .bind(w.vector.len() as i64)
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
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            body!(),
            " FROM project_findings f
              WHERE scope_id = ?1 AND status <> 'archived'
                AND (embedding_model IS NULL OR embedding_model <> ?2)
              ORDER BY updated_at, id
              LIMIT ?3"
        ))
        .bind(in_scope)
        .bind(model)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(finding).collect()
    }
}
