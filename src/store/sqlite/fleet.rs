//! Fleets: nodes, the run queue, run events, logs and per-run GitHub tokens
//! (`store::fleet` holds the types and rules).

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{FleetNodeId, FleetRunId, SessionId, TaskId, TokenId};
use crate::shared::fleet::LOG_LINE_MAX;
use crate::store::{
    ClaimOffer, ExpiredRun, FleetCredentialBinding, FleetCredentialFetch, FleetCredentialMetadata,
    FleetCredentialWrite, FleetNode, FleetRun, HarnessOffer, HeartbeatOutcome, HeartbeatReport,
    LogAppend, LogChunk, NewRun, NodeStatus, QueueRefusal, RUN_LEASE, RUN_TOKEN_GRACE, RunEvent,
    RunFilter, RunFinish, RunGithubToken, RunLogLine, RunOutcome, RunStatus, ScopeKeyKind,
    SealedFleetCredential, StoreError, StoreResult, run_short_tail, run_token_label,
};
use crate::store::{LOG_TAIL_MAX, labels_json, tail_of};

use super::SqliteStore;
use super::common::{drop_scope_key, opt_uuid, parse_text, ts, uuid_of, write_token_scope};

macro_rules! run_cols {
    () => {
        "id, task_id, project_id, node_id, node_name, slot, session_id, harness, purpose, \
         status, outcome, attempt, retry_of, requested_by, reason, max_runtime_minutes, \
         max_retries, lease_expires_at, lease_epoch, deadline_at, queued_at, claimed_at, \
         started_at, ended_at, exit_code, branch, head_sha, summary, error, log_tail, run_token_id, \
         log_bytes, require_node, require_labels_json"
    };
}

macro_rules! node_cols {
    () => {
        "id, name, token_id, status, capacity, labels_json, harnesses_json, permission_profile, \
         os, arch, version, last_heartbeat_at, created_at, removed_at"
    };
}

macro_rules! gh_cols {
    () => {
        "id, run_id, sealed, key_id, expires_at"
    };
}

/// The live statuses as SQL, for a run already claimed by a node.
macro_rules! held {
    () => {
        "('claimed', 'preparing', 'running')"
    };
}

/// The scope's live runs (`queued`, `claimed`, `preparing`, `running`).
async fn live_runs_in(tx: &mut SqliteConnection, in_scope: &str) -> StoreResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM fleet_runs
          WHERE scope_id = ?1 AND status IN ('queued', 'claimed', 'preparing', 'running')",
    )
    .bind(in_scope)
    .fetch_one(&mut *tx)
    .await?)
}

fn opt_ts(row: &SqliteRow, col: &str) -> StoreResult<Option<OffsetDateTime>> {
    let v: Option<&str> = row.try_get(col)?;
    v.map(ts::dec).transpose()
}

fn run_from(r: &SqliteRow) -> StoreResult<FleetRun> {
    let outcome: Option<&str> = r.try_get("outcome")?;
    Ok(FleetRun {
        id: uuid_of(r.try_get("id")?)?,
        task_id: uuid_of(r.try_get("task_id")?)?,
        project_id: uuid_of(r.try_get("project_id")?)?,
        node_id: opt_uuid(r, "node_id")?,
        node_name: r.try_get("node_name")?,
        slot: r.try_get::<Option<i64>, _>("slot")?.map(|s| s as u32),
        session_id: opt_uuid(r, "session_id")?,
        harness: r.try_get("harness")?,
        purpose: parse_text(r.try_get("purpose")?)?,
        status: parse_text(r.try_get("status")?)?,
        outcome: outcome.map(parse_text).transpose()?,
        attempt: r.try_get::<i64, _>("attempt")? as u32,
        retry_of: opt_uuid(r, "retry_of")?,
        requested_by: r.try_get("requested_by")?,
        reason: r.try_get("reason")?,
        max_runtime_minutes: r.try_get::<i64, _>("max_runtime_minutes")? as u32,
        max_retries: r.try_get::<i64, _>("max_retries")? as u32,
        lease_expires_at: opt_ts(r, "lease_expires_at")?,
        lease_epoch: r.try_get("lease_epoch")?,
        deadline_at: opt_ts(r, "deadline_at")?,
        queued_at: ts::dec(r.try_get("queued_at")?)?,
        claimed_at: opt_ts(r, "claimed_at")?,
        started_at: opt_ts(r, "started_at")?,
        ended_at: opt_ts(r, "ended_at")?,
        exit_code: r.try_get::<Option<i64>, _>("exit_code")?.map(|c| c as i32),
        branch: r.try_get("branch")?,
        head_sha: r.try_get("head_sha")?,
        summary: r.try_get("summary")?,
        error: r.try_get("error")?,
        log_tail: r.try_get("log_tail")?,
        run_token_id: opt_uuid(r, "run_token_id")?,
        log_bytes: r.try_get("log_bytes")?,
        require_node: r.try_get("require_node")?,
        require_labels: r
            .try_get::<Option<String>, _>("require_labels_json")?
            .map(|t| json_list(&t))
            .unwrap_or_default(),
    })
}

fn json_list<T: serde::de::DeserializeOwned>(text: &str) -> Vec<T> {
    serde_json::from_str(text).unwrap_or_default()
}

fn node_from(r: &SqliteRow) -> StoreResult<FleetNode> {
    Ok(FleetNode {
        id: uuid_of(r.try_get("id")?)?,
        name: r.try_get("name")?,
        token_id: uuid_of(r.try_get("token_id")?)?,
        status: parse_text(r.try_get("status")?)?,
        capacity: r.try_get::<i64, _>("capacity")?.max(0) as u32,
        labels: json_list(r.try_get("labels_json")?),
        harnesses: json_list(r.try_get("harnesses_json")?),
        permission_profile: r.try_get("permission_profile")?,
        os: r.try_get("os")?,
        arch: r.try_get("arch")?,
        version: r.try_get("version")?,
        last_heartbeat_at: opt_ts(r, "last_heartbeat_at")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        removed_at: opt_ts(r, "removed_at")?,
    })
}

fn gh_from(r: &SqliteRow) -> StoreResult<RunGithubToken> {
    Ok(RunGithubToken {
        id: uuid_of(r.try_get("id")?)?,
        run_id: uuid_of(r.try_get("run_id")?)?,
        sealed: r.try_get("sealed")?,
        key_id: r.try_get("key_id")?,
        expires_at: ts::dec(r.try_get("expires_at")?)?,
    })
}

/// Appends a run event inside the caller's transaction.
pub(super) async fn record_run_event(
    c: &mut SqliteConnection,
    in_scope: &str,
    run: FleetRunId,
    kind: &str,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO fleet_run_events (scope_id, id, run_id, at, kind, detail_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(in_scope)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(run.to_string())
    .bind(ts::enc(now))
    .bind(kind)
    .bind(detail.to_string())
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Revokes a token (once) and drops its scope key, inside the caller's transaction.
async fn revoke_token_in(
    c: &mut SqliteConnection,
    token: Option<TokenId>,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let Some(token) = token else {
        return Ok(());
    };
    let hash: Option<String> = sqlx::query_scalar(
        "UPDATE tokens SET revoked_at = COALESCE(revoked_at, ?1) WHERE id = ?2 RETURNING hash",
    )
    .bind(ts::enc(now))
    .bind(token.to_string())
    .fetch_optional(&mut *c)
    .await?;
    if let Some(hash) = hash {
        drop_scope_key(c, ScopeKeyKind::Token, &hash).await?;
    }
    Ok(())
}

/// Inserts a new active node for an enrollment, inside the caller's transaction. A
/// non-removed node of the same name is the same machine enrolling again: it is removed
/// and its token revoked first.
pub(super) async fn insert_node_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: FleetNodeId,
    name: &str,
    token: TokenId,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let old: Vec<String> = sqlx::query_scalar(
        "UPDATE fleet_nodes SET status = 'removed', removed_at = ?2
          WHERE scope_id = ?1 AND name = ?3 AND status <> 'removed' RETURNING token_id",
    )
    .bind(in_scope)
    .bind(ts::enc(now))
    .bind(name)
    .fetch_all(&mut *c)
    .await?;
    for t in old {
        revoke_token_in(c, Some(uuid_of(&t)?), now).await?;
    }
    sqlx::query("UPDATE tokens SET kind = 'node' WHERE id = ?1")
        .bind(token.to_string())
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "INSERT INTO fleet_nodes (scope_id, id, name, token_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(in_scope)
    .bind(id.to_string())
    .bind(name)
    .bind(token.to_string())
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The session bind (plan §2.4): the first session created with a run's token is the
/// run's session, and the run turns `running`. Inside `create_session`'s transaction.
pub(super) async fn bind_session_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    token: TokenId,
    session: SessionId,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let bound: Option<String> = sqlx::query_scalar(
        "UPDATE fleet_runs SET session_id = ?2, status = 'running', started_at = ?3
          WHERE scope_id = ?1 AND run_token_id = ?4 AND session_id IS NULL
            AND status IN ('claimed', 'preparing')
          RETURNING id",
    )
    .bind(in_scope)
    .bind(session.to_string())
    .bind(ts::enc(now))
    .bind(token.to_string())
    .fetch_optional(&mut *c)
    .await?;
    if let Some(run) = bound {
        record_run_event(
            c,
            in_scope,
            uuid_of(&run)?,
            "session_bound",
            serde_json::json!({ "session": session }),
            now,
        )
        .await?;
    }
    Ok(())
}

/// Cancels the live run of `task` (the human closed or released it), inside the caller's
/// transaction.
pub(super) async fn cancel_task_runs_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let rows = sqlx::query(
        "UPDATE fleet_runs SET status = 'cancelled', ended_at = ?2
          WHERE scope_id = ?1 AND task_id = ?3
            AND status IN ('queued', 'claimed', 'preparing', 'running')
          RETURNING id, run_token_id",
    )
    .bind(in_scope)
    .bind(ts::enc(now))
    .bind(task.to_string())
    .fetch_all(&mut *c)
    .await?;
    for r in rows {
        let run: FleetRunId = uuid_of(r.try_get("id")?)?;
        revoke_token_in(c, opt_uuid(&r, "run_token_id")?, now).await?;
        record_run_event(
            c,
            in_scope,
            run,
            "cancelled",
            serde_json::json!({ "by": "human" }),
            now,
        )
        .await?;
    }
    Ok(())
}

/// The live run that reserves `task` against a claimant without its token, read inside
/// the claim's transaction: its id and the node it runs on.
pub(super) async fn reserving_run_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Option<(FleetRunId, Option<String>)>> {
    let row = sqlx::query(
        "SELECT id, node_name FROM fleet_runs
          WHERE scope_id = ?1 AND task_id = ?2
            AND status IN ('queued', 'claimed', 'preparing', 'running')",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| Ok((uuid_of(r.try_get("id")?)?, r.try_get("node_name")?)))
        .transpose()
}

/// Whether `token` is the run token of a live, claimed run of `task`.
pub(super) async fn holds_live_run_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    token: TokenId,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM fleet_runs
                         WHERE scope_id = ?1 AND task_id = ?2 AND run_token_id = ?3
                           AND status IN ",
        held!(),
        ")"
    ))
    .bind(in_scope)
    .bind(task.to_string())
    .bind(token.to_string())
    .fetch_one(&mut *c)
    .await?)
}

async fn run_in(
    c: &mut SqliteConnection,
    in_scope: &str,
    run: FleetRunId,
) -> StoreResult<Option<FleetRun>> {
    sqlx::query(concat!(
        "SELECT ",
        run_cols!(),
        " FROM fleet_runs WHERE scope_id = ?1 AND id = ?2"
    ))
    .bind(in_scope)
    .bind(run.to_string())
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(run_from)
    .transpose()
}

/// Cuts `text` to at most `max` bytes on a character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl SqliteStore {
    pub(super) async fn fleet_queue_run(
        &self,
        run: &NewRun,
    ) -> StoreResult<Result<FleetRun, QueueRefusal>> {
        self.fleet_queue_run_with_dispatch(run, None).await
    }

    pub(super) async fn fleet_queue_operator_run(
        &self,
        run: &NewRun,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Result<FleetRun, QueueRefusal>> {
        self.fleet_queue_run_with_dispatch(run, Some((token, request_id)))
            .await
    }

    async fn fleet_queue_run_with_dispatch(
        &self,
        run: &NewRun,
        dispatch: Option<(crate::domain::TokenId, uuid::Uuid)>,
    ) -> StoreResult<Result<FleetRun, QueueRefusal>> {
        let in_scope = self.db.scope();
        let now = ts::enc(run.now);
        let mut tx = self.db.write().await?;
        let inserted = sqlx::query(
            "INSERT INTO fleet_runs (scope_id, id, task_id, project_id, harness, purpose,
                                     status, requested_by, reason, max_runtime_minutes,
                                     max_retries, queued_at, require_node,
                                     require_labels_json)
             SELECT ?1, ?2, t.id, t.project_id, ?3, ?4, 'queued', ?5, ?6, ?7, ?8, ?9, ?11, ?12
               FROM tasks t
              WHERE t.scope_id = ?1 AND t.id = ?10
                AND (t.status = 'open'
                     OR (t.status IN ('claimed', 'planning') AND t.lease_expires_at < ?9)
                     OR (t.status IN ('claimed', 'planning', 'blocked', 'review', 'delivering')
                         AND EXISTS (SELECT 1 FROM fleet_runs e
                                      WHERE e.scope_id = ?1 AND e.task_id = t.id
                                        AND e.session_id = t.owner_session_id
                                        AND e.status NOT IN
                                            ('queued', 'claimed', 'preparing', 'running'))))
                AND (?13 IS NULL
                     OR (SELECT COUNT(*) FROM fleet_runs l
                          WHERE l.scope_id = ?1
                            AND l.status IN ('queued', 'claimed', 'preparing', 'running')) < ?13)
                AND (?14 = 0
                     OR NOT EXISTS (SELECT 1 FROM sessions s
                                     WHERE s.scope_id = ?1 AND s.wake_task_id = t.id
                                       AND s.wake_until > ?9))
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(run.id.to_string())
        .bind(&run.harness)
        .bind(run.purpose.as_str())
        .bind(&run.requested_by)
        .bind(&run.reason)
        .bind(i64::from(run.max_runtime_minutes))
        .bind(i64::from(run.max_retries))
        .bind(&now)
        .bind(run.task.to_string())
        .bind(&run.require_node)
        .bind(labels_json(&run.require_labels))
        .bind(run.max_live.map(i64::from))
        .bind(run.unreserved_only)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !inserted {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM tasks WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(run.task.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
            let refusal = match status {
                None => QueueRefusal::NoTask,
                Some(status) => match reserving_run_in(&mut tx, in_scope, run.task).await? {
                    Some((live, _)) => QueueRefusal::AlreadyLive(live),
                    None => match run.max_live {
                        Some(max) if live_runs_in(&mut tx, in_scope).await? >= i64::from(max) => {
                            QueueRefusal::Limit(max)
                        }
                        _ => QueueRefusal::NotEligible(parse_text(&status)?),
                    },
                },
            };
            tx.commit().await?;
            return Ok(Err(refusal));
        }
        record_run_event(
            &mut tx,
            in_scope,
            run.id,
            "queued",
            serde_json::json!({ "by": run.requested_by, "purpose": run.purpose.as_str() }),
            run.now,
        )
        .await?;
        if let Some((token, request_id)) = dispatch {
            let completed = sqlx::query(
                "UPDATE operator_task_dispatches SET completed=1
                  WHERE scope_id=?1 AND token_id=?2 AND request_id=?3 AND task_id=?4",
            )
            .bind(in_scope)
            .bind(token.to_string())
            .bind(request_id.to_string())
            .bind(run.task.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if completed != 1 {
                return Err(StoreError::Conflict("dispatch request changed".into()));
            }
        }
        let row = run_in(&mut tx, in_scope, run.id)
            .await?
            .ok_or(StoreError::NotFound("fleet run"))?;
        tx.commit().await?;
        Ok(Ok(row))
    }

    pub(super) async fn fleet_claim(
        &self,
        node: FleetNodeId,
        offer: &ClaimOffer,
    ) -> StoreResult<Option<FleetRun>> {
        let in_scope = self.db.scope();
        let now = offer.now;
        let mut tx = self.db.write().await?;
        let Some(n) = sqlx::query(
            "SELECT name, capacity, labels_json FROM fleet_nodes
              WHERE scope_id = ?1 AND id = ?2 AND status = 'active'",
        )
        .bind(in_scope)
        .bind(node.to_string())
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let name: String = n.try_get("name")?;
        let capacity: i64 = n.try_get("capacity")?;
        let labels: String = n.try_get("labels_json")?;
        let used: Vec<i64> = sqlx::query_scalar(concat!(
            "SELECT slot FROM fleet_runs WHERE scope_id = ?1 AND node_id = ?2 AND status IN ",
            held!()
        ))
        .bind(in_scope)
        .bind(node.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let Some(slot) = (1..=capacity).find(|s| !used.contains(s)) else {
            return Ok(None);
        };
        if let Some(max) = offer.max_running {
            let running: i64 = sqlx::query_scalar(concat!(
                "SELECT COUNT(*) FROM fleet_runs WHERE scope_id = ?1 AND status IN ",
                held!()
            ))
            .bind(in_scope)
            .fetch_one(&mut *tx)
            .await?;
            if running >= i64::from(max) {
                return Ok(None);
            }
        }
        let harnesses = serde_json::to_string(&offer.harnesses).unwrap_or_default();
        let picked: Option<String> = sqlx::query_scalar(concat!(
            "SELECT r.id FROM fleet_runs r JOIN tasks t ON t.scope_id = ?1 AND t.id = r.task_id
              WHERE r.scope_id = ?1 AND r.status = 'queued'
                AND r.harness IN (SELECT value FROM json_each(?2))
                AND (r.require_node IS NULL OR r.require_node = ?3)
                AND (r.require_labels_json IS NULL
                     OR NOT EXISTS (SELECT 1 FROM json_each(r.require_labels_json) w
                                     WHERE w.value NOT IN (SELECT value FROM json_each(?4))))
                AND NOT (r.reason = 'autonomy'
                         AND r.harness IN (SELECT value FROM json_each(?5)))
              ORDER BY ",
            priority_rank!(),
            " DESC, r.queued_at, r.id LIMIT 1"
        ))
        .bind(in_scope)
        .bind(&harnesses)
        .bind(&name)
        .bind(&labels)
        .bind(serde_json::to_string(&offer.held_autonomy).unwrap_or_default())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(picked) = picked else {
            return Ok(None);
        };
        let run: FleetRunId = uuid_of(&picked)?;
        let max_minutes: i64 = sqlx::query_scalar(
            "SELECT max_runtime_minutes FROM fleet_runs WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(&picked)
        .fetch_one(&mut *tx)
        .await?;
        let deadline = now + time::Duration::minutes(max_minutes);
        let now_s = ts::enc(now);
        sqlx::query(
            "INSERT INTO tokens (id, label, hash, created_at, kind, expires_at)
             VALUES (?1, ?2, ?3, ?4, 'run', ?5)",
        )
        .bind(offer.token_id.to_string())
        .bind(run_token_label(run))
        .bind(&offer.token_hash)
        .bind(&now_s)
        .bind(ts::enc(deadline + RUN_TOKEN_GRACE))
        .execute(&mut *tx)
        .await?;
        write_token_scope(
            &mut tx,
            in_scope,
            &offer.token_id.to_string(),
            &offer.token_hash,
            true,
            &now_s,
        )
        .await?;
        let claimed = sqlx::query(concat!(
            "UPDATE fleet_runs
                SET status = 'claimed', node_id = ?2, node_name = ?3, slot = ?4,
                    lease_epoch = lease_epoch + 1, lease_expires_at = ?5, claimed_at = ?6,
                    deadline_at = ?7, run_token_id = ?8
              WHERE scope_id = ?1 AND id = ?9 AND status = 'queued'
              RETURNING ",
            run_cols!()
        ))
        .bind(in_scope)
        .bind(node.to_string())
        .bind(&name)
        .bind(slot)
        .bind(ts::enc(now + RUN_LEASE))
        .bind(&now_s)
        .bind(ts::enc(deadline))
        .bind(offer.token_id.to_string())
        .bind(&picked)
        .fetch_one(&mut *tx)
        .await?;
        let claimed = run_from(&claimed)?;
        record_run_event(
            &mut tx,
            in_scope,
            run,
            "claimed",
            serde_json::json!({ "node": name, "slot": slot, "epoch": claimed.lease_epoch }),
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(claimed))
    }

    pub(super) async fn fleet_heartbeat(
        &self,
        node: FleetNodeId,
        r: &HeartbeatReport,
    ) -> StoreResult<Option<HeartbeatOutcome>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let status: Option<String> = sqlx::query_scalar(
            "UPDATE fleet_nodes
                SET harnesses_json = ?2, capacity = ?3, labels_json = ?4, version = ?5, os = ?6,
                    arch = ?7, permission_profile = ?8, last_heartbeat_at = ?9,
                    status = CASE WHEN ?10 IS NULL THEN status
                                  WHEN ?10 = 1 THEN 'draining' ELSE 'active' END
              WHERE scope_id = ?1 AND id = ?11 AND status <> 'removed'
              RETURNING status",
        )
        .bind(in_scope)
        .bind(serde_json::to_string(&r.harnesses).unwrap_or_default())
        .bind(i64::from(r.capacity))
        .bind(serde_json::to_string(&r.labels).unwrap_or_default())
        .bind(&r.version)
        .bind(&r.os)
        .bind(&r.arch)
        .bind(&r.permission_profile)
        .bind(ts::enc(r.now))
        .bind(r.drain)
        .bind(node.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(status) = status else {
            return Ok(None);
        };
        let mut cancel = Vec::new();
        for (run, epoch) in &r.active {
            let renewed = sqlx::query(concat!(
                "UPDATE fleet_runs SET lease_expires_at = ?2
                  WHERE scope_id = ?1 AND id = ?3 AND node_id = ?4 AND lease_epoch = ?5
                    AND lease_expires_at >= ?6
                    AND (deadline_at IS NULL OR deadline_at > ?6) AND status IN ",
                held!()
            ))
            .bind(in_scope)
            .bind(ts::enc(r.now + RUN_LEASE))
            .bind(run.to_string())
            .bind(node.to_string())
            .bind(epoch)
            .bind(ts::enc(r.now))
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if renewed == 0 {
                cancel.push(*run);
            }
        }
        tx.commit().await?;
        Ok(Some(HeartbeatOutcome {
            drain: status == NodeStatus::Draining.as_str(),
            cancel,
        }))
    }

    pub(super) async fn fleet_phase(
        &self,
        run: FleetRunId,
        epoch: i64,
        detail: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let moved: Option<String> = sqlx::query_scalar(concat!(
            "UPDATE fleet_runs
                SET status = CASE WHEN status = 'claimed' THEN 'preparing' ELSE status END
              WHERE scope_id = ?1 AND id = ?2 AND lease_epoch = ?3 AND status IN ",
            held!(),
            " RETURNING status"
        ))
        .bind(in_scope)
        .bind(run.to_string())
        .bind(epoch)
        .fetch_optional(&mut *tx)
        .await?;
        if moved.is_some() {
            record_run_event(
                &mut tx,
                in_scope,
                run,
                "preparing",
                serde_json::json!({ "detail": detail }),
                now,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(moved.is_some())
    }

    pub(super) async fn fleet_append_log(
        &self,
        run: FleetRunId,
        epoch: i64,
        chunks: &[LogChunk],
        cap: i64,
        now: OffsetDateTime,
    ) -> StoreResult<Option<LogAppend>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let bytes: Option<i64> = sqlx::query_scalar(concat!(
            "SELECT log_bytes FROM fleet_runs
              WHERE scope_id = ?1 AND id = ?2 AND lease_epoch = ?3 AND status IN ",
            held!()
        ))
        .bind(in_scope)
        .bind(run.to_string())
        .bind(epoch)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(start) = bytes else {
            return Ok(None);
        };
        let mut total = start;
        let mut accepted = 0u32;
        let mut capped = total >= cap;
        for chunk in chunks {
            if capped {
                break;
            }
            let text = cut(&chunk.text, LOG_LINE_MAX);
            let len = text.len() as i64;
            if total + len > cap {
                capped = true;
                break;
            }
            let added = sqlx::query(
                "INSERT INTO fleet_run_logs (scope_id, run_id, seq, at, stream, text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
            )
            .bind(in_scope)
            .bind(run.to_string())
            .bind(chunk.seq)
            .bind(ts::enc(now))
            .bind(&chunk.stream)
            .bind(text)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if added == 1 {
                total += len;
                accepted += 1;
            }
        }
        // A capped run reads as full, so it is capped (and recorded) once.
        if capped {
            total = total.max(cap);
        }
        sqlx::query("UPDATE fleet_runs SET log_bytes = ?2 WHERE scope_id = ?1 AND id = ?3")
            .bind(in_scope)
            .bind(total)
            .bind(run.to_string())
            .execute(&mut *tx)
            .await?;
        if capped && start < cap {
            record_run_event(
                &mut tx,
                in_scope,
                run,
                "log_capped",
                serde_json::json!({ "bytes": total }),
                now,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Some(LogAppend { accepted, capped }))
    }

    pub(super) async fn fleet_finish(
        &self,
        run: FleetRunId,
        epoch: i64,
        f: &RunFinish,
    ) -> StoreResult<Option<FleetRun>> {
        let in_scope = self.db.scope();
        let status = f.status();
        let error = match (&f.error, f.auth_failed) {
            (Some(e), _) => Some(e.clone()),
            (None, true) => Some("harness login expired".to_string()),
            (None, false) => None,
        };
        let mut tx = self.db.write().await?;
        let ended = sqlx::query(concat!(
            "UPDATE fleet_runs
                SET status = ?2, ended_at = ?3, exit_code = ?4, summary = ?5, branch = ?6,
                    head_sha = ?7, error = ?8, log_tail = ?11
              WHERE scope_id = ?1 AND id = ?9 AND lease_epoch = ?10 AND status IN ",
            held!(),
            " RETURNING ",
            run_cols!()
        ))
        .bind(in_scope)
        .bind(status.as_str())
        .bind(ts::enc(f.now))
        .bind(i64::from(f.exit_code))
        .bind(&f.summary)
        .bind(&f.branch)
        .bind(&f.head_sha)
        .bind(&error)
        .bind(run.to_string())
        .bind(epoch)
        .bind(f.log_tail.as_deref().map(|t| tail_of(t, LOG_TAIL_MAX)))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(ended) = ended else {
            return Ok(None);
        };
        let ended = run_from(&ended)?;
        revoke_token_in(&mut tx, ended.run_token_id, f.now).await?;
        if f.auth_failed
            && let Some(node) = ended.node_id
        {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT harnesses_json FROM fleet_nodes WHERE scope_id = ?1 AND id = ?2",
            )
            .bind(in_scope)
            .bind(node.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            let mut harnesses: Vec<HarnessOffer> =
                stored.as_deref().map(json_list).unwrap_or_default();
            for h in harnesses.iter_mut().filter(|h| h.name == ended.harness) {
                h.login = "needs_login".to_string();
            }
            sqlx::query(
                "UPDATE fleet_nodes SET harnesses_json = ?2 WHERE scope_id = ?1 AND id = ?3",
            )
            .bind(in_scope)
            .bind(serde_json::to_string(&harnesses).unwrap_or_default())
            .bind(node.to_string())
            .execute(&mut *tx)
            .await?;
        }
        record_run_event(
            &mut tx,
            in_scope,
            run,
            status.as_str(),
            serde_json::json!({ "exit_code": f.exit_code, "auth_failed": f.auth_failed }),
            f.now,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(ended))
    }

    pub(super) async fn fleet_cancel(
        &self,
        run: FleetRunId,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<FleetRun>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let ended = sqlx::query(concat!(
            "UPDATE fleet_runs SET status = 'cancelled', ended_at = ?2
              WHERE scope_id = ?1 AND id = ?3
                AND status IN ('queued', 'claimed', 'preparing', 'running')
              RETURNING ",
            run_cols!()
        ))
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(run.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(ended) = ended else {
            return Ok(None);
        };
        let ended = run_from(&ended)?;
        revoke_token_in(&mut tx, ended.run_token_id, now).await?;
        record_run_event(
            &mut tx,
            in_scope,
            run,
            "cancelled",
            serde_json::json!({ "by": by }),
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(ended))
    }

    pub(super) async fn fleet_expire(&self, now: OffsetDateTime) -> StoreResult<Vec<ExpiredRun>> {
        let in_scope = self.db.scope();
        let now_s = ts::enc(now);
        let mut tx = self.db.write().await?;
        let timed_out = sqlx::query(concat!(
            "UPDATE fleet_runs SET status = 'timed_out', ended_at = ?2
              WHERE scope_id = ?1 AND deadline_at < ?2 AND status IN ",
            held!(),
            " RETURNING ",
            run_cols!()
        ))
        .bind(in_scope)
        .bind(&now_s)
        .fetch_all(&mut *tx)
        .await?;
        let lost = sqlx::query(concat!(
            "UPDATE fleet_runs SET status = 'lost', ended_at = ?2
              WHERE scope_id = ?1 AND lease_expires_at < ?2 AND status IN ",
            held!(),
            " RETURNING ",
            run_cols!()
        ))
        .bind(in_scope)
        .bind(&now_s)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for row in timed_out.iter().chain(&lost) {
            let run = run_from(row)?;
            revoke_token_in(&mut tx, run.run_token_id, now).await?;
            record_run_event(
                &mut tx,
                in_scope,
                run.id,
                run.status.as_str(),
                serde_json::json!({ "attempt": run.attempt }),
                now,
            )
            .await?;
            let mut retry = None;
            if run.status == RunStatus::Lost
                && run.attempt < super::super::fleet::MAX_LOST_ATTEMPT_CHAIN
                && run.attempt <= run.max_retries
            {
                let id = FleetRunId::new();
                let added = sqlx::query(
                    "INSERT INTO fleet_runs (scope_id, id, task_id, project_id, harness, purpose,
                                             status, attempt, retry_of, requested_by, reason,
                                             max_runtime_minutes, max_retries, queued_at,
                                             require_node, require_labels_json)
                     SELECT ?1, ?2, task_id, project_id, harness, purpose, 'queued', attempt + 1,
                            id, requested_by, reason, max_runtime_minutes, max_retries, ?3,
                            require_node, require_labels_json
                       FROM fleet_runs WHERE scope_id = ?1 AND id = ?4
                     ON CONFLICT DO NOTHING",
                )
                .bind(in_scope)
                .bind(id.to_string())
                .bind(&now_s)
                .bind(run.id.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if added == 1 {
                    record_run_event(
                        &mut tx,
                        in_scope,
                        id,
                        "queued",
                        serde_json::json!({ "retry_of": run.id }),
                        now,
                    )
                    .await?;
                    record_run_event(
                        &mut tx,
                        in_scope,
                        run.id,
                        "retried",
                        serde_json::json!({ "retry": id }),
                        now,
                    )
                    .await?;
                    retry = run_in(&mut tx, in_scope, id).await?;
                }
            }
            out.push(ExpiredRun { run, retry });
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn fleet_set_outcome(
        &self,
        run: FleetRunId,
        outcome: RunOutcome,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let set = sqlx::query(
            "UPDATE fleet_runs SET outcome = ?2
              WHERE scope_id = ?1 AND id = ?3 AND outcome IS NULL
                AND status NOT IN ('queued', 'claimed', 'preparing', 'running')",
        )
        .bind(in_scope)
        .bind(outcome.as_str())
        .bind(run.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if set {
            record_run_event(
                &mut tx,
                in_scope,
                run,
                "settled",
                serde_json::json!({ "outcome": outcome.as_str() }),
                now,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(set)
    }

    pub(super) async fn fleet_nodes(&self) -> StoreResult<Vec<FleetNode>> {
        sqlx::query(concat!(
            "SELECT ",
            node_cols!(),
            " FROM fleet_nodes WHERE scope_id = ?1 ORDER BY name, created_at"
        ))
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(node_from)
        .collect()
    }

    pub(super) async fn fleet_node_by_token(
        &self,
        token: TokenId,
    ) -> StoreResult<Option<FleetNode>> {
        sqlx::query(concat!(
            "SELECT ",
            node_cols!(),
            " FROM fleet_nodes WHERE scope_id = ?1 AND token_id = ?2"
        ))
        .bind(self.db.scope())
        .bind(token.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(node_from)
        .transpose()
    }

    pub(super) async fn fleet_set_node_status(
        &self,
        node: FleetNodeId,
        status: NodeStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let token: Option<String> = sqlx::query_scalar(
            "UPDATE fleet_nodes
                SET status = ?2,
                    removed_at = CASE WHEN ?2 = 'removed' THEN ?3 ELSE removed_at END
              WHERE scope_id = ?1 AND id = ?4 AND status <> 'removed'
              RETURNING token_id",
        )
        .bind(in_scope)
        .bind(status.as_str())
        .bind(ts::enc(now))
        .bind(node.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if status == NodeStatus::Removed
            && let Some(t) = &token
        {
            revoke_token_in(&mut tx, Some(uuid_of(t)?), now).await?;
        }
        tx.commit().await?;
        Ok(token.is_some())
    }

    pub(super) async fn fleet_run(&self, run: FleetRunId) -> StoreResult<Option<FleetRun>> {
        let mut conn = self.db.read().await?;
        run_in(&mut conn, self.db.scope(), run).await
    }

    pub(super) async fn fleet_runs(&self, filter: &RunFilter) -> StoreResult<Vec<FleetRun>> {
        sqlx::query(concat!(
            "SELECT ",
            run_cols!(),
            " FROM fleet_runs
              WHERE scope_id = ?1 AND (?2 IS NULL OR task_id = ?2)
                AND (?3 = 0 OR status IN ('queued', 'claimed', 'preparing', 'running'))
                AND (?5 = 0 OR (outcome IS NULL
                                AND status NOT IN ('queued', 'claimed', 'preparing', 'running')))
                AND (?6 = 0 OR status NOT IN ('queued', 'claimed', 'preparing', 'running'))
              ORDER BY CASE WHEN ?6 = 1 THEN ended_at END DESC, queued_at DESC, id DESC
              LIMIT ?4"
        ))
        .bind(self.db.scope())
        .bind(filter.task.map(|t| t.to_string()))
        .bind(filter.live_only)
        .bind(i64::from(filter.limit.max(1)))
        .bind(filter.unsettled)
        .bind(filter.ended_only)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(run_from)
        .collect()
    }

    pub(super) async fn fleet_run_events(&self, run: FleetRunId) -> StoreResult<Vec<RunEvent>> {
        sqlx::query(
            "SELECT id, run_id, at, kind, detail_json FROM fleet_run_events
              WHERE scope_id = ?1 AND run_id = ?2 ORDER BY at, id",
        )
        .bind(self.db.scope())
        .bind(run.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok(RunEvent {
                id: uuid_of(r.try_get("id")?)?,
                run_id: uuid_of(r.try_get("run_id")?)?,
                at: ts::dec(r.try_get("at")?)?,
                kind: r.try_get("kind")?,
                detail: serde_json::from_str(r.try_get("detail_json")?).unwrap_or_default(),
            })
        })
        .collect()
    }

    pub(super) async fn fleet_run_logs(
        &self,
        run: FleetRunId,
        after_seq: i64,
        limit: u32,
    ) -> StoreResult<Vec<RunLogLine>> {
        sqlx::query(
            "SELECT seq, at, stream, text FROM fleet_run_logs
              WHERE scope_id = ?1 AND run_id = ?2 AND seq > ?3 ORDER BY seq LIMIT ?4",
        )
        .bind(self.db.scope())
        .bind(run.to_string())
        .bind(after_seq)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok(RunLogLine {
                seq: r.try_get("seq")?,
                at: ts::dec(r.try_get("at")?)?,
                stream: r.try_get("stream")?,
                text: r.try_get("text")?,
            })
        })
        .collect()
    }

    pub(super) async fn fleet_run_log_tail(
        &self,
        run: FleetRunId,
        limit: u32,
    ) -> StoreResult<Vec<RunLogLine>> {
        let mut lines = sqlx::query(
            "SELECT seq, at, stream, text FROM fleet_run_logs
              WHERE scope_id = ?1 AND run_id = ?2 AND stream <> 'stdout'
              ORDER BY seq DESC LIMIT ?3",
        )
        .bind(self.db.scope())
        .bind(run.to_string())
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok(RunLogLine {
                seq: r.try_get("seq")?,
                at: ts::dec(r.try_get("at")?)?,
                stream: r.try_get("stream")?,
                text: r.try_get("text")?,
            })
        })
        .collect::<StoreResult<Vec<_>>>()?;
        lines.reverse();
        Ok(lines)
    }

    pub(super) async fn fleet_run_by_short(&self, short: &str) -> StoreResult<Option<FleetRunId>> {
        let Some(tail) = run_short_tail(short) else {
            return Ok(None);
        };
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM fleet_runs WHERE scope_id = ?1 AND lower(substr(id, -8)) = ?2 LIMIT 2",
        )
        .bind(self.db.scope())
        .bind(tail)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        match ids.as_slice() {
            [only] => Ok(Some(uuid_of(only)?)),
            _ => Ok(None),
        }
    }

    pub(super) async fn fleet_credentials(&self) -> StoreResult<Vec<FleetCredentialMetadata>> {
        sqlx::query("SELECT id, provider, config_version, status, config_json, created_at, expires_at FROM fleet_credentials WHERE scope_id = ?1 ORDER BY provider, id")
            .bind(self.db.scope()).fetch_all(&mut *self.db.read().await?).await?.iter().map(|r| Ok(FleetCredentialMetadata {
                id: r.try_get("id")?, provider: r.try_get("provider")?, config_version: r.try_get("config_version")?, status: r.try_get("status")?,
                config: serde_json::from_str(r.try_get("config_json")?).map_err(|e| StoreError::Corrupt(format!("fleet credential config: {e}")))?,
                created_at: ts::dec(r.try_get("created_at")?)?, expires_at: opt_ts(r, "expires_at")?,
            })).collect()
    }

    pub(super) async fn fleet_credential_bindings(
        &self,
        credential: &str,
    ) -> StoreResult<Vec<FleetCredentialBinding>> {
        sqlx::query("SELECT credential_id, harness, node_id FROM fleet_credential_bindings WHERE scope_id = ?1 AND credential_id = ?2 ORDER BY harness, node_id")
            .bind(self.db.scope()).bind(credential).fetch_all(&mut *self.db.read().await?).await?.iter().map(|r| Ok(FleetCredentialBinding {
                credential_id: r.try_get("credential_id")?, harness: r.try_get("harness")?, node_id: opt_uuid(r, "node_id")?,
            })).collect()
    }

    pub(super) async fn fleet_credential_audit(
        &self,
    ) -> StoreResult<Vec<crate::store::FleetCredentialAuditRecord>> {
        sqlx::query("SELECT id,action,actor,credential_id,provider,config_version,harness,node_id,at FROM fleet_credential_audit WHERE scope_id=?1 ORDER BY at,id")
            .bind(self.db.scope()).fetch_all(&mut *self.db.read().await?).await?.iter().map(|r| Ok(crate::store::FleetCredentialAuditRecord {
                id: r.try_get("id")?, action: r.try_get("action")?, actor: r.try_get("actor")?,
                credential_id: r.try_get("credential_id")?, provider: r.try_get("provider")?,
                config_version: r.try_get("config_version")?, harness: r.try_get("harness")?,
                node_id: opt_uuid(r, "node_id")?, at: ts::dec(r.try_get("at")?)?,
            })).collect()
    }

    pub(super) async fn fleet_put_credential(
        &self,
        c: &FleetCredentialWrite,
        actor: &str,
        at: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let result = sqlx::query("INSERT INTO fleet_credentials (scope_id,id,provider,config_version,config_json,status,sealed,key_id,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(scope_id,id) DO UPDATE SET provider=excluded.provider,config_version=excluded.config_version,config_json=excluded.config_json,status=excluded.status,sealed=excluded.sealed,key_id=excluded.key_id,created_at=excluded.created_at,expires_at=excluded.expires_at WHERE fleet_credentials.config_version + 1 = excluded.config_version")
            .bind(self.db.scope()).bind(&c.id).bind(&c.provider).bind(c.config_version).bind(c.config.to_string()).bind(&c.status).bind(&c.sealed).bind(&c.key_id).bind(ts::enc(c.created_at)).bind(c.expires_at.map(ts::enc))
            .execute(&mut *tx).await?;
        if result.rows_affected() > 0 {
            sqlx::query("INSERT INTO fleet_credential_audit(scope_id,id,action,actor,credential_id,provider,config_version,at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")
                .bind(self.db.scope()).bind(uuid::Uuid::now_v7().to_string())
                .bind(if c.config_version == 1 { "create" } else { "rotate" })
                .bind(actor).bind(&c.id).bind(&c.provider).bind(c.config_version).bind(ts::enc(at))
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn fleet_bind_credential(
        &self,
        b: &FleetCredentialBinding,
        actor: &str,
        at: OffsetDateTime,
    ) -> StoreResult<bool> {
        let node = b.node_id.map(|id| id.to_string());
        let mut tx = self.db.write().await?;
        let result = sqlx::query("INSERT INTO fleet_credential_bindings(scope_id,credential_id,harness,node_id,node_key) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(scope_id,credential_id,harness,node_key) DO UPDATE SET node_id=excluded.node_id")
            .bind(self.db.scope()).bind(&b.credential_id).bind(&b.harness).bind(&node).bind(node.as_deref().unwrap_or("")).execute(&mut *tx).await?;
        if result.rows_affected() > 0 {
            let metadata = sqlx::query(
                "SELECT provider,config_version FROM fleet_credentials WHERE scope_id=?1 AND id=?2",
            )
            .bind(self.db.scope())
            .bind(&b.credential_id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO fleet_credential_audit(scope_id,id,action,actor,credential_id,provider,config_version,harness,node_id,at) VALUES(?1,?2,'bind',?3,?4,?5,?6,?7,?8,?9)")
                .bind(self.db.scope()).bind(uuid::Uuid::now_v7().to_string()).bind(actor).bind(&b.credential_id)
                .bind(metadata.try_get::<String, _>("provider")?).bind(metadata.try_get::<i64, _>("config_version")?)
                .bind(&b.harness).bind(node).bind(ts::enc(at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    pub(super) async fn fleet_unbind_credential(
        &self,
        b: &FleetCredentialBinding,
        actor: &str,
        at: OffsetDateTime,
    ) -> StoreResult<bool> {
        let node = b.node_id.map(|id| id.to_string());
        let mut tx = self.db.write().await?;
        let metadata = sqlx::query("SELECT c.provider,c.config_version FROM fleet_credential_bindings b JOIN fleet_credentials c ON c.scope_id=b.scope_id AND c.scope_id=?1 AND c.id=b.credential_id WHERE b.scope_id=?1 AND b.credential_id=?2 AND b.harness=?3 AND b.node_key=?4")
            .bind(self.db.scope()).bind(&b.credential_id).bind(&b.harness).bind(node.as_deref().unwrap_or("")).fetch_optional(&mut *tx).await?;
        let r = sqlx::query("DELETE FROM fleet_credential_bindings WHERE scope_id=?1 AND credential_id=?2 AND harness=?3 AND node_key=?4")
            .bind(self.db.scope()).bind(&b.credential_id).bind(&b.harness).bind(node.as_deref().unwrap_or("")).execute(&mut *tx).await?;
        if r.rows_affected() > 0 {
            let metadata = metadata.ok_or_else(|| {
                StoreError::Corrupt("fleet credential binding has no credential".into())
            })?;
            sqlx::query("INSERT INTO fleet_credential_audit(scope_id,id,action,actor,credential_id,provider,config_version,harness,node_id,at) VALUES(?1,?2,'unbind',?3,?4,?5,?6,?7,?8,?9)")
                .bind(self.db.scope()).bind(uuid::Uuid::now_v7().to_string()).bind(actor).bind(&b.credential_id)
                .bind(metadata.try_get::<String, _>("provider")?).bind(metadata.try_get::<i64, _>("config_version")?)
                .bind(&b.harness).bind(node).bind(ts::enc(at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(r.rows_affected() > 0)
    }

    pub(super) async fn fleet_fetch_run_credential(
        &self,
        f: FleetCredentialFetch,
    ) -> StoreResult<Option<SealedFleetCredential>> {
        let mut tx = self.db.write().await?;
        let node = f.node.to_string();
        let run = sqlx::query("SELECT r.harness FROM fleet_runs r JOIN fleet_nodes n ON n.scope_id=r.scope_id AND n.scope_id=?1 AND n.id=r.node_id WHERE r.scope_id=?1 AND r.id=?2 AND r.node_id=?3 AND r.lease_epoch=?4 AND r.status IN ('claimed','preparing','running') AND r.lease_expires_at>?5 AND n.status='active'")
            .bind(self.db.scope()).bind(f.run.to_string()).bind(&node).bind(f.epoch).bind(ts::enc(f.now)).fetch_optional(&mut *tx).await?;
        let Some(run) = run else {
            tx.rollback().await?;
            return Ok(None);
        };
        let harness: String = run.try_get("harness")?;
        if let Some(row) = sqlx::query("SELECT node_id,lease_epoch,credential_id,provider,config_version,config_json,sealed,key_id,harness,binding_node_id FROM fleet_credential_fetches WHERE scope_id=?1 AND run_id=?2")
            .bind(self.db.scope()).bind(f.run.to_string()).fetch_optional(&mut *tx).await?
        {
            if row.try_get::<String, _>("node_id")? != node
                || row.try_get::<i64, _>("lease_epoch")? != f.epoch
            {
                tx.rollback().await?;
                return Ok(None);
            }
            let credential_id: String = row.try_get("credential_id")?;
            let result = SealedFleetCredential {
                credential_id: credential_id.clone(),
                provider: row.try_get("provider")?,
                config_version: row.try_get("config_version")?,
                config: serde_json::from_str(row.try_get("config_json")?)
                    .map_err(|e| StoreError::Corrupt(format!("fleet credential config: {e}")))?,
                sealed: row.try_get("sealed")?,
                key_id: row.try_get("key_id")?,
                binding: FleetCredentialBinding {
                    credential_id,
                    harness: row.try_get("harness")?,
                    node_id: opt_uuid(&row, "binding_node_id")?,
                },
            };
            tx.commit().await?;
            return Ok(Some(result));
        }

        let Some(row) = sqlx::query("SELECT c.id,c.provider,c.config_version,c.config_json,c.sealed,c.key_id,b.harness,b.node_id FROM fleet_credential_bindings b JOIN fleet_credentials c ON c.scope_id=b.scope_id AND c.scope_id=?1 AND c.id=b.credential_id WHERE b.scope_id=?1 AND b.harness=?2 AND (b.node_id=?3 OR b.node_id IS NULL) AND c.status='active' AND (c.expires_at IS NULL OR c.expires_at>?4) ORDER BY CASE WHEN b.node_id=?3 THEN 0 ELSE 1 END, c.id ASC LIMIT 1")
            .bind(self.db.scope()).bind(&harness).bind(&node).bind(ts::enc(f.now)).fetch_optional(&mut *tx).await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        let credential_id: String = row.try_get("id")?;
        let provider: String = row.try_get("provider")?;
        let config_version: i64 = row.try_get("config_version")?;
        let config_json: String = row.try_get("config_json")?;
        let sealed: Vec<u8> = row.try_get("sealed")?;
        let key_id: String = row.try_get("key_id")?;
        let binding_node_id: Option<FleetNodeId> = opt_uuid(&row, "node_id")?;
        sqlx::query("INSERT INTO fleet_credential_fetches(scope_id,run_id,node_id,lease_epoch,credential_id,provider,config_version,config_json,sealed,key_id,harness,binding_node_id,fetched_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)")
            .bind(self.db.scope()).bind(f.run.to_string()).bind(&node).bind(f.epoch).bind(&credential_id).bind(&provider).bind(config_version).bind(&config_json).bind(&sealed).bind(&key_id).bind(&harness).bind(binding_node_id.map(|id| id.to_string())).bind(ts::enc(f.now)).execute(&mut *tx).await?;
        let result = SealedFleetCredential {
            credential_id: credential_id.clone(),
            provider,
            config_version,
            config: serde_json::from_str(&config_json)
                .map_err(|e| StoreError::Corrupt(format!("fleet credential config: {e}")))?,
            sealed,
            key_id,
            binding: FleetCredentialBinding {
                credential_id,
                harness,
                node_id: binding_node_id,
            },
        };
        tx.commit().await?;
        Ok(Some(result))
    }

    pub(super) async fn fleet_put_github_token(
        &self,
        t: &RunGithubToken,
        epoch: i64,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let stored = sqlx::query(concat!(
            "INSERT INTO fleet_run_github_tokens
                 (scope_id, id, run_id, sealed, key_id, expires_at, created_at)
             SELECT ?1, ?2, r.id, ?4, ?5, ?6, ?7 FROM fleet_runs r
              WHERE r.scope_id = ?1 AND r.id = ?3 AND r.lease_epoch = ?8 AND r.status IN ",
            held!()
        ))
        .bind(self.db.scope())
        .bind(t.id.to_string())
        .bind(t.run_id.to_string())
        .bind(&t.sealed)
        .bind(&t.key_id)
        .bind(ts::enc(t.expires_at))
        .bind(ts::enc(now))
        .bind(epoch)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn fleet_github_token(
        &self,
        run: FleetRunId,
        fresh_until: OffsetDateTime,
    ) -> StoreResult<Option<RunGithubToken>> {
        sqlx::query(concat!(
            "SELECT ",
            gh_cols!(),
            " FROM fleet_run_github_tokens
              WHERE scope_id = ?1 AND run_id = ?2 AND revoked_at IS NULL AND expires_at > ?3
              ORDER BY expires_at DESC LIMIT 1"
        ))
        .bind(self.db.scope())
        .bind(run.to_string())
        .bind(ts::enc(fresh_until))
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(gh_from)
        .transpose()
    }

    pub(super) async fn fleet_github_tokens_to_revoke(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<RunGithubToken>> {
        sqlx::query(
            "SELECT g.id, g.run_id, g.sealed, g.key_id, g.expires_at
               FROM fleet_run_github_tokens g
               JOIN fleet_runs r ON r.scope_id = ?1 AND r.id = g.run_id
              WHERE g.scope_id = ?1 AND g.revoked_at IS NULL
                AND (g.expires_at <= ?2
                     OR r.status NOT IN ('queued', 'claimed', 'preparing', 'running'))
              ORDER BY g.expires_at LIMIT 200",
        )
        .bind(self.db.scope())
        .bind(ts::enc(now))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(gh_from)
        .collect()
    }

    pub(super) async fn fleet_mark_github_token_revoked(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE fleet_run_github_tokens SET revoked_at = COALESCE(revoked_at, ?2)
              WHERE scope_id = ?1 AND id = ?3",
        )
        .bind(self.db.scope())
        .bind(ts::enc(now))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn fleet_prune_logs(
        &self,
        before: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<u64> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "DELETE FROM fleet_run_logs WHERE scope_id = ?1 AND rowid IN
                (SELECT rowid FROM fleet_run_logs WHERE scope_id = ?1 AND at < ?2 LIMIT ?3)",
        )
        .bind(self.db.scope())
        .bind(ts::enc(before))
        .bind(i64::from(limit))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
}
