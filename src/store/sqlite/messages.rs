//! Messages, inboxes and receipts.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{
    Actor, Address, AgentId, Importance, InboxItem, Message, MessageId, MessageKind, ProjectId,
    SessionId, TaskId, TokenId,
};
use crate::store::{
    AttentionThresholds, ConversationItem, DirectChatMessage, HumanUnread, InboxFilter,
    MessageReceipt, PusherNoteRequest, Recipient, StoreError, StoreResult, options_from,
};

use super::SqliteStore;
use super::common::{insert_message, materialize_for, opt_uuid, parse_text, ts, uuid_of};
use super::scoped_pool::ScopedPool;

/// Message columns (alias `m`) as a literal, so queries stay static SQL.
macro_rules! message_cols {
    () => {
        "m.id, m.project_id, m.from_agent_id, m.from_session_id, m.to_kind, m.to_id, m.task_id,
         m.subject, m.body, m.importance, m.reply_to, m.created_at, m.kind, m.options"
    };
}

/// Recipient rows (alias-free, so usable in `UPDATE`) belonging to `?2` agent / `?3` session:
/// the agent's own rows, or the session's. For the human both are NULL, which matches only
/// the human's rows. `?1` is the scope; the caller filters the rows themselves on it.
macro_rules! owned_rows {
    () => {
        "((recipient_session_id IS NULL
           AND (recipient_agent_id IS ?2
                OR recipient_agent_id IN (SELECT f.id FROM agents f
                                           WHERE f.scope_id = ?1 AND f.merged_into = ?2)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = ?3))"
    };
}

/// `owned_rows` (alias `r`) joined to `messages m`, minus agent rows for mail the agent sent
/// itself. An agent's rows include those of agents folded into it by a project merge, which
/// are never rewritten: "its own mail" compares the stored sender with the row's own
/// recipient, and when two of its rows hold one message only one is listed (its own row
/// first, else the lowest id), so mail still unread on either stays unread.
macro_rules! inbox_rows {
    () => {
        concat!(
            owned_rows!(),
            " AND (r.recipient_session_id IS NOT NULL OR m.from_agent_id IS NOT
             r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.scope_id = ?1 AND r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS NOT r.recipient_agent_id
                     AND (r2.recipient_agent_id = ?2
                          OR (r.recipient_agent_id IS NOT ?2
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f
                                    WHERE f.scope_id = ?1 AND f.merged_into = ?2)))))"
        )
    };
}

fn message_from(row: &SqliteRow) -> StoreResult<Message> {
    let kind = parse_text(row.try_get("kind")?)?;
    let to_id: Option<uuid::Uuid> = opt_uuid(row, "to_id")?;
    let created_at = ts::dec(row.try_get("created_at")?)?;
    Ok(Message {
        id: uuid_of(row.try_get("id")?)?,
        project_id: opt_uuid(row, "project_id")?,
        from: Actor::from_ids(
            opt_uuid(row, "from_agent_id")?,
            opt_uuid(row, "from_session_id")?,
        ),
        to: Address::from_columns(row.try_get("to_kind")?, to_id).map_err(StoreError::Corrupt)?,
        subject: row.try_get("subject")?,
        body: row.try_get("body")?,
        importance: parse_text(row.try_get("importance")?)?,
        task_id: opt_uuid(row, "task_id")?,
        reply_to: opt_uuid(row, "reply_to")?,
        created_at,
        kind,
        options: options_from(row.try_get("options")?)?,
    })
}

/// `(agent, session)` bind values of a recipient.
fn recipient_binds(to: Recipient) -> (Option<String>, Option<String>) {
    let (agent, session) = to.ids();
    (agent.map(|a| a.to_string()), session.map(|s| s.to_string()))
}

/// Gives the recipient a row for every project / task message now due to it. The human's
/// rows are all written at send time (`insert_message`), so it has nothing to materialise.
async fn materialize(
    conn: &mut SqliteConnection,
    in_scope: &str,
    to: Recipient,
) -> StoreResult<()> {
    match to {
        Recipient::Human => Ok(()),
        Recipient::Agent { agent, .. } => {
            materialize_for(conn, in_scope, Some(&agent.to_string())).await
        }
    }
}

/// The human's open rows (alias `r`), joined to their messages (alias `m`) in scope `?1`:
/// literally the predicate of the partial index `message_recipients_human_open`, which every
/// read of them names.
macro_rules! human_open_rows {
    () => {
        " FROM message_recipients r INDEXED BY message_recipients_human_open
          JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
         WHERE r.scope_id = ?1 AND r.recipient_agent_id IS NULL
           AND r.recipient_session_id IS NULL AND r.acked_at IS NULL"
    };
}

/// `Store::open_owner_mail` on the caller's connection.
pub(super) async fn open_owner_mail_in(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: crate::domain::TaskId,
) -> StoreResult<Vec<Message>> {
    sqlx::query(concat!(
        "SELECT ",
        message_cols!(),
        human_open_rows!(),
        " AND m.task_id = ?2 AND m.kind <> 'plan' AND m.from_agent_id IS NOT NULL
         ORDER BY m.created_at, m.id"
    ))
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(message_from)
    .collect()
}

/// `inbox` for the human (binds as `inbox`'s; `?2`, `?3` unused): `inbox_rows` for the human
/// is its open rows of mail an agent sent. The rows with a sequence are walked in
/// `message_recipients_human_open_seq` order up to the limit, then (only under a filter, as
/// `inbox`) the rows still without one by message, so a long unread list is never sorted.
#[doc(hidden)]
pub fn human_inbox_sql() -> &'static str {
    macro_rules! part {
        ($seq:literal, $order:literal) => {
            concat!(
                "SELECT * FROM (SELECT ",
                message_cols!(),
                ", r.rowid AS r_rowid, r.delivered_at AS r_delivered_at, r.read_at AS r_read_at,
                   r.inbox_seq AS r_seq, m.seq AS m_seq
                 FROM message_recipients r INDEXED BY message_recipients_human_open_seq
                 JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
                WHERE r.scope_id = ?1 AND r.recipient_agent_id IS NULL
                  AND r.recipient_session_id IS NULL AND r.acked_at IS NULL
                  AND m.from_agent_id IS NOT NULL AND ",
                $seq,
                " AND (?4 IS NULL OR m.project_id = ?4)
                  AND (?5 IS NULL OR m.task_id = ?5)
                  AND (?6 IS NULL OR m.importance = ?6)
                  AND (?8 IS NULL
                       OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                          >= ?8)
                  AND (?9 IS NULL OR r.inbox_seq IS NULL OR r.inbox_seq > COALESCE((
                       SELECT r.inbox_seq FROM messages m
                         JOIN message_recipients r ON r.scope_id = ?1 AND r.message_id = m.id
                        WHERE m.scope_id = ?1 AND m.id = ?9 AND r.inbox_seq IS NOT NULL
                          AND r.recipient_agent_id IS NULL AND r.recipient_session_id IS NULL
                          AND m.from_agent_id IS NOT NULL
                        LIMIT 1), 0))
                ORDER BY ",
                $order,
                " LIMIT ?7)"
            )
        };
    }
    concat!(
        "SELECT * FROM (",
        part!("r.inbox_seq IS NOT NULL", "r.inbox_seq"),
        " UNION ALL ",
        part!(
            "r.inbox_seq IS NULL AND (?4 IS NOT NULL OR ?5 IS NOT NULL OR ?6 IS NOT NULL
               OR ?8 IS NOT NULL)",
            "m.seq"
        ),
        ") ORDER BY (r_seq IS NULL), r_seq, m_seq LIMIT ?7"
    )
}

/// `unread_count` for the human (`?2` importance or NULL): its open rows of mail an agent sent.
#[doc(hidden)]
pub fn human_unread_sql() -> &'static str {
    concat!(
        "SELECT COUNT(*)",
        human_open_rows!(),
        " AND m.from_agent_id IS NOT NULL AND (?2 IS NULL OR m.importance = ?2)"
    )
}

/// `human_attention`: `?2` limit, `?3` thresholds (`AttentionThresholds::to_json`: the
/// message's live project's rank, else `*`), `?4` snooze mode (0 every message, 1 those whose
/// Reply card is not snoozed at `?5`, 2 only those whose card is).
#[doc(hidden)]
pub fn human_attention_sql() -> &'static str {
    concat!(
        "SELECT ",
        message_cols!(),
        human_open_rows!(),
        " AND ((CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                  >= COALESCE(
                      json_extract(?3, '$.\"' || (SELECT COALESCE(p.merged_into, p.id)
                                                     FROM projects p
                                                    WHERE p.scope_id = ?1
                                                      AND p.id = m.project_id) || '\"'),
                      json_extract(?3, '$.\"*\"'))
                OR m.options IS NOT NULL)
           AND m.kind <> 'plan'
           AND (?4 = 0 OR (?4 = 2) = EXISTS (
                    SELECT 1 FROM needs_you_hides h
                     WHERE h.scope_id = ?1 AND h.card_key = 'reply:' || m.id
                       AND (h.until IS NULL OR h.until > ?5)))
         ORDER BY m.seq LIMIT ?2"
    )
}

/// `human_attention_split`: `$1` scope, `$2` per-bucket limit, `$3` thresholds and `$4` now.
/// Rank each snooze bucket after evaluating the common candidate set once.
fn human_attention_split_sql() -> &'static str {
    concat!(
        "WITH candidates AS MATERIALIZED (
             SELECT m.seq, ",
        message_cols!(),
        ", EXISTS (
                 SELECT 1 FROM needs_you_hides h
                  WHERE h.scope_id = ?1 AND h.card_key = 'reply:' || m.id
                    AND (h.until IS NULL OR h.until > ?4)
             ) AS snoozed",
        human_open_rows!(),
        " AND ((CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                   >= COALESCE(
                       json_extract(?3, '$.\"' || (SELECT COALESCE(p.merged_into, p.id)
                                                      FROM projects p
                                                     WHERE p.scope_id = ?1
                                                       AND p.id = m.project_id) || '\"'),
                       json_extract(?3, '$.\"*\"'))
                 OR m.options IS NOT NULL)
            AND m.kind <> 'plan'
         ), ranked AS (
             SELECT candidates.*,
                    ROW_NUMBER() OVER (PARTITION BY snoozed ORDER BY seq) AS bucket_rank
               FROM candidates
         )
         SELECT * FROM ranked WHERE bucket_rank <= ?2 ORDER BY snoozed, seq"
    )
}

/// `urgent_attention_tasks`: the tasks of the human's open urgent rows, each once.
#[doc(hidden)]
pub fn urgent_attention_tasks_sql() -> &'static str {
    concat!(
        "SELECT DISTINCT m.task_id",
        human_open_rows!(),
        " AND m.importance = 'urgent' AND m.kind <> 'plan' AND m.task_id IS NOT NULL
         ORDER BY m.task_id"
    )
}

/// Runs a per-id `UPDATE` (binds `?1` scope, `?2` agent, `?3` session, `?4` now, `?5` message
/// id) on the recipient's rows after materialising them; returns the rows changed.
async fn update_owned(
    db: &ScopedPool,
    to: Recipient,
    ids: &[MessageId],
    now: OffsetDateTime,
    sql: &'static str,
) -> StoreResult<u64> {
    let (agent, session) = recipient_binds(to);
    let now = ts::enc(now);
    let mut tx = db.write().await?;
    materialize(&mut tx, db.scope(), to).await?;
    let mut changed = 0;
    for id in ids {
        changed += sqlx::query(sql)
            .bind(db.scope())
            .bind(&agent)
            .bind(&session)
            .bind(&now)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(changed)
}

/// An FTS5 query matching every whitespace-separated word of `query` as a literal phrase, so
/// FTS syntax characters in the input are never parsed as operators.
fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

impl SqliteStore {
    pub(super) async fn insert_free_pusher_note(
        &self,
        req: &PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM tasks f
                JOIN task_prs pr ON pr.task_id = ?3 AND pr.scope_id = ?1
                                  AND pr.repo = ?4 AND pr.number = ?5
                WHERE f.scope_id = ?1 AND f.id = ?2 AND f.created_by_agent_id IS NULL
                  AND f.parent_id IS NOT NULL
                  AND substr(f.body, -length(?7)) = ?7
                  AND (pr.task_id = f.parent_id OR EXISTS
                       (SELECT 1 FROM tasks sibling WHERE sibling.scope_id = ?1
                          AND sibling.id = pr.task_id
                          AND sibling.parent_id = f.parent_id))
                  AND NOT (f.status = 'claimed' AND COALESCE(f.lease_expires_at > ?6, 0)
                           AND f.owner_agent_id IS NOT NULL AND f.owner_session_id IS NOT NULL
                           AND f.owner_session_id IS NOT
                               (SELECT owner_session_id FROM tasks p WHERE p.scope_id = ?1
                                  AND p.id = pr.task_id))
            )",
        )
        .bind(in_scope)
        .bind(req.followup_id.to_string())
        .bind(req.pr_task_id.to_string())
        .bind(&req.repo)
        .bind(req.number)
        .bind(ts::enc(req.now))
        .bind(&req.terminal_tag)
        .fetch_one(&mut *tx)
        .await?;
        if !eligible {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, in_scope, &req.message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_autonomy_turn_reminder(
        &self,
        session: SessionId,
        busy_since: OffsetDateTime,
        now: OffsetDateTime,
        cooldown_minutes: u32,
        candidates: &[TaskId],
        message: &Message,
    ) -> StoreResult<Option<Message>> {
        if candidates.is_empty() || message.to != Address::Session(session) {
            return Ok(None);
        }
        let in_scope = self.db.scope();
        let ids = serde_json::to_string(
            &candidates
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        )
        .expect("task ids serialize");
        let since = ts::enc(busy_since);
        let cooldown_at = ts::enc(now - time::Duration::minutes(cooldown_minutes.into()));
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        let claimed = sqlx::query(
            "INSERT INTO turn_reminders (scope_id, session_id, busy_since, sent_at)
             SELECT ?1, ?2, ?3, ?4
              WHERE EXISTS (SELECT 1 FROM sessions s WHERE s.scope_id = ?1 AND s.id = ?2
                AND NOT EXISTS (SELECT 1 FROM json_each(?5) c WHERE NOT EXISTS (
                  SELECT 1 FROM tasks t WHERE t.scope_id = ?1 AND t.id = c.value
                    AND t.owner_session_id = s.id AND t.owner_agent_id = s.agent_id
                    AND t.status = 'claimed' AND t.created_at <= ?3
                    AND NOT EXISTS (SELECT 1 FROM task_events e WHERE e.scope_id = ?1
                      AND e.task_id = t.id AND e.created_at > ?3
                      AND ((e.actor_agent_id = s.agent_id AND e.actor_session_id = s.id
                            AND e.kind IN ('claimed','blocked','review','done','cancelled','released'))
                        OR e.kind IN ('pr_linked','pr_relinked','pr_unlinked','pr_paths','stage_reached')))
                    AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.scope_id = ?1
                      AND m.task_id = t.id AND m.from_agent_id = s.agent_id
                      AND m.from_session_id = s.id AND m.created_at > ?3 AND m.kind = 'message'))))
             ON CONFLICT (scope_id, session_id) DO UPDATE
                SET busy_since = excluded.busy_since, sent_at = excluded.sent_at
              WHERE turn_reminders.busy_since <> excluded.busy_since
                AND turn_reminders.sent_at <= ?6",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(&since)
        .bind(&now)
        .bind(ids)
        .bind(cooldown_at)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(None);
        }
        let stored = insert_message(&mut tx, in_scope, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let stored = insert_message(&mut tx, in_scope, message, token).await?;
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn insert_message_once(
        &self,
        message: &Message,
    ) -> StoreResult<Option<Message>> {
        let in_scope = self.db.scope();
        // The write transaction holds the database's write lock from its start.
        let mut tx = self.db.write().await?;
        let there: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM messages
                             WHERE scope_id = ?1 AND task_id = ?2 AND subject = ?3)",
        )
        .bind(in_scope)
        .bind(message.task_id.map(|t| t.to_string()))
        .bind(message.subject.as_deref())
        .fetch_one(&mut *tx)
        .await?;
        if there {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, in_scope, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        let in_scope = self.db.scope();
        // The write transaction holds the database's write lock from its start.
        let mut tx = self.db.write().await?;
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tasks
                             WHERE scope_id = ?1 AND id = ?2 AND status = 'requested'
                               AND version = ?3)",
        )
        .bind(in_scope)
        .bind(message.task_id.map(|t| t.to_string()))
        .bind(version)
        .fetch_one(&mut *tx)
        .await?;
        if !pending {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, in_scope, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let stored = insert_message(&mut tx, in_scope, message, None).await?;
        if let Some(original) = message.reply_to {
            sqlx::query(
                "UPDATE message_recipients
                    SET acked_at = ?2, delivered_at = COALESCE(delivered_at, ?2),
                        read_at = COALESCE(read_at, ?2)
                  WHERE scope_id = ?1 AND message_id = ?3 AND recipient_agent_id IS NULL
                    AND recipient_session_id IS NULL AND acked_at IS NULL",
            )
            .bind(in_scope)
            .bind(ts::enc(now))
            .bind(original.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn settle_question(
        &self,
        message: &Message,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Message>> {
        let Some(original) = message.reply_to else {
            return Ok(None);
        };
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let archived = sqlx::query(
            "UPDATE message_recipients
                SET acked_at = ?2, delivered_at = COALESCE(delivered_at, ?2), settled_note = ?4
              WHERE scope_id = ?1 AND message_id = ?3 AND recipient_agent_id IS NULL
                AND recipient_session_id IS NULL AND acked_at IS NULL",
        )
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(original.to_string())
        .bind(&message.body)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if archived == 0 {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, in_scope, message, token).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.scope_id = ?1 AND m.id = ?2"
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(message_from)
        .transpose()
    }

    pub(super) async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        let in_scope = self.db.scope();
        let (agent, session) = recipient_binds(to);
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        materialize(&mut tx, in_scope, to).await?;
        let human = to == Recipient::Human;
        if human {
            assign_human_inbox_sequences(&mut tx, in_scope).await?;
        } else {
            assign_inbox_sequences(&mut tx, in_scope, &agent, &session).await?;
        }
        let sql = if human {
            human_inbox_sql()
        } else {
            concat!(
            "SELECT ",
            message_cols!(),
            ", r.rowid AS r_rowid, r.delivered_at AS r_delivered_at, r.read_at AS r_read_at
             FROM message_recipients r JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
             WHERE r.scope_id = ?1 AND r.acked_at IS NULL
               AND (r.inbox_seq IS NOT NULL OR (r.inbox_seq IS NULL
                    AND (?4 IS NOT NULL OR ?5 IS NOT NULL OR ?6 IS NOT NULL OR ?8 IS NOT NULL))) AND ",
            inbox_rows!(),
            " AND (?4 IS NULL OR m.project_id = ?4)
              AND (?5 IS NULL OR m.task_id = ?5)
              AND (?6 IS NULL OR m.importance = ?6)
              AND (?8 IS NULL
                   OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                      >= ?8)
              AND (?9 IS NULL OR r.inbox_seq IS NULL OR r.inbox_seq > COALESCE((
                   SELECT r.inbox_seq FROM messages m
                    JOIN message_recipients r
                      ON r.scope_id = ?1 AND r.message_id = m.id
                   WHERE m.scope_id = ?1 AND m.id = ?9 AND r.inbox_seq IS NOT NULL AND ",
            inbox_rows!(),
            " LIMIT 1
              ), 0))
             ORDER BY (r.inbox_seq IS NULL), r.inbox_seq, m.seq LIMIT ?7"
            )
        };
        let rows = sqlx::query(sql)
            .bind(in_scope)
            .bind(&agent)
            .bind(&session)
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.task.map(|t| t.to_string()))
            .bind(filter.importance.map(|i| i.as_str()))
            .bind(filter.limit.map_or(-1, i64::from))
            .bind(filter.min_importance.map(|i| i.rank()))
            .bind(filter.after.map(|id| id.to_string()))
            .fetch_all(&mut *tx)
            .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in &rows {
            let delivered: Option<&str> = row.try_get("r_delivered_at")?;
            let delivered_at = match delivered {
                Some(t) => ts::dec(t)?,
                None => {
                    sqlx::query(
                        "UPDATE message_recipients SET delivered_at = ?2
                                 WHERE scope_id = ?1 AND rowid = ?3",
                    )
                    .bind(in_scope)
                    .bind(&now)
                    .bind(row.try_get::<i64, _>("r_rowid")?)
                    .execute(&mut *tx)
                    .await?;
                    ts::dec(&now)?
                }
            };
            let read: Option<&str> = row.try_get("r_read_at")?;
            items.push(InboxItem {
                message: message_from(row)?,
                delivered_at,
                read_at: read.map(ts::dec).transpose()?,
            });
        }
        tx.commit().await?;
        Ok(items)
    }

    pub(super) async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        update_owned(
            &self.db,
            to,
            ids,
            now,
            concat!(
                "UPDATE message_recipients
                    SET acked_at = ?4, acked_by_session_id = ?3,
                        delivered_at = COALESCE(delivered_at, ?4)
                  WHERE scope_id = ?1 AND message_id = ?5 AND acked_at IS NULL AND ",
                owned_rows!()
            ),
        )
        .await
    }

    pub(super) async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        update_owned(
            &self.db,
            to,
            ids,
            now,
            concat!(
                "UPDATE message_recipients
                    SET read_at = ?4, delivered_at = COALESCE(delivered_at, ?4)
                  WHERE scope_id = ?1 AND message_id = ?5 AND read_at IS NULL AND ",
                owned_rows!()
            ),
        )
        .await
    }

    pub(super) async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        if to == Recipient::Human {
            let n: i64 = sqlx::query_scalar(human_unread_sql())
                .bind(self.db.scope())
                .bind(importance.map(|i| i.as_str()))
                .fetch_one(&mut *self.db.read().await?)
                .await?;
            return Ok(n as u64);
        }
        let (agent, session) = recipient_binds(to);
        let n: i64 = sqlx::query_scalar(concat!(
            "SELECT (SELECT COUNT(*) FROM message_recipients r
                     JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
                     WHERE r.scope_id = ?1 AND r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND (?4 IS NULL OR m.importance = ?4))
              + (SELECT COUNT(*) FROM messages m WHERE m.scope_id = ?1 AND ",
            pending_messages!(),
            " AND (?4 IS NULL OR m.importance = ?4))"
        ))
        .bind(self.db.scope())
        .bind(&agent)
        .bind(&session)
        .bind(importance.map(|i| i.as_str()))
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(n as u64)
    }

    pub(super) async fn undelivered_direct_mail(
        &self,
        to: Recipient,
        after: Option<MessageId>,
    ) -> StoreResult<Vec<Message>> {
        let (agent, session) = recipient_binds(to);
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM message_recipients r JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
             WHERE r.scope_id = ?1 AND r.acked_at IS NULL AND r.delivered_at IS NULL AND ",
            inbox_rows!(),
            " AND m.to_kind IN ('agent', 'session')
              AND m.seq > COALESCE((SELECT c.seq FROM messages c
                                     WHERE c.scope_id = ?1 AND c.id = ?4), 0)
             ORDER BY m.seq"
        ))
        .bind(self.db.scope())
        .bind(&agent)
        .bind(&session)
        .bind(after.map(|a| a.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages_fts JOIN messages m ON m.scope_id = ?1 AND m.seq = messages_fts.rowid
             WHERE messages_fts MATCH ?2 AND (?3 IS NULL OR m.project_id = ?3)
             ORDER BY m.seq DESC LIMIT ?4"
        ))
        .bind(in_scope)
        .bind(fts_query(query))
        .bind(project.map(|p| p.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.scope_id = ?1 AND m.task_id = ?2 ORDER BY m.seq"
        ))
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn latest_thread_messages(
        &self,
        ids: &[TaskId],
        kind: MessageKind,
    ) -> StoreResult<Vec<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM (SELECT DISTINCT value AS listed_id FROM json_each(?2)) j
              CROSS JOIN messages m
             WHERE m.scope_id = ?1 AND m.task_id = j.listed_id AND m.kind = ?3
               AND m.seq = (SELECT MAX(b.seq) FROM messages b
                             WHERE b.scope_id = ?1 AND b.task_id = j.listed_id AND b.kind = ?3)"
        ))
        .bind(in_scope)
        .bind(super::tasks::listed(ids))
        .bind(kind.as_str())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.scope_id = ?1 AND m.task_id = ?2
               AND (?3 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.scope_id = ?1
                 AND b.id = ?3))
             ORDER BY m.seq DESC LIMIT ?4"
        ))
        .bind(in_scope)
        .bind(task.to_string())
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.scope_id = ?1 AND (?2 IS NULL OR m.project_id = ?2)
               AND (?3 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.scope_id = ?1
                 AND b.id = ?3))
             ORDER BY m.seq DESC LIMIT ?4"
        ))
        .bind(in_scope)
        .bind(project.map(|p| p.to_string()))
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    pub(super) async fn human_attention(
        &self,
        limit: u32,
        min: &AttentionThresholds,
    ) -> StoreResult<Vec<Message>> {
        self.attention(limit, min, 0, None).await
    }

    pub(super) async fn human_attention_split(
        &self,
        limit: u32,
        min: &AttentionThresholds,
        now: OffsetDateTime,
    ) -> StoreResult<(Vec<Message>, Vec<Message>)> {
        let rows = sqlx::query(human_attention_split_sql())
            .bind(self.db.scope())
            .bind(i64::from(limit))
            .bind(min.to_json())
            .bind(ts::enc(now))
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        let (mut shown, mut snoozed) = (Vec::new(), Vec::new());
        for row in &rows {
            let message = message_from(row)?;
            if row.try_get::<i64, _>("snoozed")? != 0 {
                snoozed.push(message);
            } else {
                shown.push(message);
            }
        }
        Ok((shown, snoozed))
    }

    /// `human_attention`; `snoozed` 0 lists every message, 1 those whose Reply card is not
    /// snoozed at `now`, 2 only those whose card is.
    async fn attention(
        &self,
        limit: u32,
        min: &AttentionThresholds,
        snoozed: i64,
        now: Option<OffsetDateTime>,
    ) -> StoreResult<Vec<Message>> {
        sqlx::query(human_attention_sql())
            .bind(self.db.scope())
            .bind(i64::from(limit))
            .bind(min.to_json())
            .bind(snoozed)
            .bind(now.map(ts::enc))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(message_from)
            .collect()
    }

    pub(super) async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        sqlx::query(urgent_attention_tasks_sql())
            .bind(self.db.scope())
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| uuid_of(row.try_get("task_id")?))
            .collect()
    }

    pub(super) async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        let in_scope = self.db.scope();
        // shortcut: walks messages newest first and filters (no index on the sender); fine
        // for a page, add one if chat reads show up in the store timings. The read state
        // comes from the message's own recipient rows (the human's, else the agent's).
        let rows = sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            ", COALESCE(m.from_agent_id, m.to_id) AS conv_agent,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.scope_id = ?1 AND r.message_id = m.id
                          AND r.recipient_agent_id IS NULL AND r.recipient_session_id IS NULL
                          AND r.read_at IS NULL AND r.acked_at IS NULL) AS unread,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.scope_id = ?1 AND r.message_id = m.id
                          AND r.recipient_agent_id IS NOT NULL
                          AND r.delivered_at IS NOT NULL) AS delivered,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.scope_id = ?1 AND r.message_id = m.id
                          AND r.recipient_agent_id IS NOT NULL
                          AND r.acked_at IS NOT NULL) AS acked,
               (SELECT r.settled_note FROM message_recipients r
                 WHERE r.scope_id = ?1 AND r.message_id = m.id
                   AND r.recipient_agent_id IS NULL AND r.recipient_session_id IS NULL
                 LIMIT 1) AS settled
             FROM messages m
             WHERE m.scope_id = ?1
               AND ((m.to_kind = 'human' AND m.from_agent_id IS NOT NULL
                     AND (?2 IS NULL OR m.from_agent_id = ?2))
                    OR (m.to_kind = 'agent' AND m.from_agent_id IS NULL
                        AND (?2 IS NULL OR m.to_id = ?2)))
               AND (?3 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.scope_id = ?1
                 AND b.id = ?3))
             ORDER BY m.seq DESC LIMIT ?4"
        ))
        .bind(in_scope)
        .bind(agent.map(|a| a.to_string()))
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ConversationItem {
                    message: message_from(row)?,
                    agent: uuid_of(row.try_get("conv_agent")?)?,
                    unread: row.try_get::<i64, _>("unread")? != 0,
                    delivered: row.try_get::<i64, _>("delivered")? != 0,
                    acked: row.try_get::<i64, _>("acked")? != 0,
                    settled: row.try_get("settled")?,
                })
            })
            .collect()
    }

    pub(super) async fn direct_chats(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<DirectChatMessage>> {
        // The cursor uses the same predicate as the page. An ineligible cursor yields a
        // NULL sequence, so it cannot paginate through the scope's other messages.
        let rows = sqlx::query(
            "WITH direct AS NOT MATERIALIZED (
                SELECT m.seq, m.id, m.subject, m.body, m.created_at,
                       m.to_kind = 'human' AS from_agent,
                       a.id AS agent_id, a.project_id, a.host, a.harness
                  FROM messages m
                  JOIN agents a ON a.id = COALESCE(m.from_agent_id, m.to_id) AND a.scope_id = ?1
                 WHERE m.scope_id = ?1 AND m.kind = 'message' AND m.task_id IS NULL
                   AND ((m.to_kind = 'human' AND m.from_agent_id IS NOT NULL
                         AND m.from_session_id IS NOT NULL)
                     OR (m.to_kind = 'agent' AND m.from_agent_id IS NULL
                         AND m.from_session_id IS NULL))
                   AND (?2 IS NULL OR a.id = ?2)
             )
             SELECT id, subject, body, created_at, from_agent, agent_id, project_id, host, harness
               FROM direct
              WHERE ?3 IS NULL OR seq < (SELECT seq FROM direct WHERE id = ?3)
              ORDER BY seq DESC LIMIT ?4",
        )
        .bind(self.db.scope())
        .bind(agent.map(|a| a.to_string()))
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(DirectChatMessage {
                    id: uuid_of(row.try_get("id")?)?,
                    agent_id: uuid_of(row.try_get("agent_id")?)?,
                    project_id: opt_uuid(row, "project_id")?,
                    host: row.try_get("host")?,
                    harness: row.try_get("harness")?,
                    from_agent: row.try_get::<i64, _>("from_agent")? != 0,
                    subject: row.try_get("subject")?,
                    body: row.try_get("body")?,
                    created_at: ts::dec(row.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn human_unread_counts(&self) -> StoreResult<HumanUnread> {
        let (open, chat): (i64, i64) = sqlx::query_as(concat!(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN r.read_at IS NULL AND m.to_kind = 'human'
                                      THEN 1 ELSE 0 END), 0)",
            human_open_rows!(),
            " AND m.from_agent_id IS NOT NULL"
        ))
        .bind(self.db.scope())
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(HumanUnread {
            open: open as u64,
            chat: chat as u64,
        })
    }

    pub(super) async fn message_receipts(
        &self,
        ids: &[MessageId],
    ) -> StoreResult<Vec<MessageReceipt>> {
        let in_scope = self.db.scope();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query(
                "SELECT COUNT(*) AS n_rows, COUNT(delivered_at) AS n_delivered,
                        COUNT(read_at) AS n_read,
                        EXISTS (SELECT 1 FROM messages r WHERE r.scope_id = ?1
                          AND r.reply_to = ?2) AS replied
                 FROM message_recipients WHERE scope_id = ?1 AND message_id = ?2",
            )
            .bind(in_scope)
            .bind(id.to_string())
            .fetch_one(&mut *self.db.read().await?)
            .await?;
            let count = |name: &str| -> StoreResult<u32> {
                let n: i64 = row.try_get(name)?;
                Ok(u32::try_from(n).unwrap_or(u32::MAX))
            };
            out.push(MessageReceipt {
                id: *id,
                recipients: count("n_rows")?,
                delivered: count("n_delivered")?,
                read: count("n_read")?,
                replied: row.try_get::<i64, _>("replied")? != 0,
            });
        }
        Ok(out)
    }
}

/// Assign recipient delivery order after materialization. The scope row write lock serializes
/// inbox reads until they commit the sequence assignments and read their page. Messages that
/// commit after this statement keep a NULL sequence and join a later page after this cursor.
/// `assign_inbox_sequences` for the human: its open rows of mail an agent sent that have no
/// sequence yet, found through `message_recipients_human_open_seq`.
async fn assign_human_inbox_sequences(
    tx: &mut SqliteConnection,
    in_scope: &str,
) -> StoreResult<()> {
    const BATCH: i64 = 1000;
    sqlx::query("UPDATE scopes SET inbox_seq = inbox_seq WHERE id = ?1")
        .bind(in_scope)
        .execute(&mut *tx)
        .await?;
    let start: i64 = sqlx::query_scalar("SELECT inbox_seq FROM scopes WHERE id = ?1")
        .bind(in_scope)
        .fetch_one(&mut *tx)
        .await?;
    let assigned = sqlx::query(
        "WITH candidates AS MATERIALIZED (
             SELECT r.rowid AS rid,
                    ROW_NUMBER() OVER (ORDER BY m.seq, r.rowid) AS ordinal
               FROM message_recipients r INDEXED BY message_recipients_human_open_seq
               JOIN messages m ON m.scope_id = ?1 AND m.id = r.message_id
              WHERE r.scope_id = ?1 AND r.recipient_agent_id IS NULL
                AND r.recipient_session_id IS NULL AND r.acked_at IS NULL
                AND r.inbox_seq IS NULL AND m.from_agent_id IS NOT NULL
              ORDER BY m.seq LIMIT ?3
         )
         UPDATE message_recipients
            SET inbox_seq = ?2 + (SELECT c.ordinal FROM candidates c
                                  WHERE c.rid = message_recipients.rowid)
          WHERE scope_id = ?1 AND rowid IN (SELECT rid FROM candidates)",
    )
    .bind(in_scope)
    .bind(start)
    .bind(BATCH)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    if assigned > 0 {
        sqlx::query("UPDATE scopes SET inbox_seq = inbox_seq + ?2 WHERE id = ?1")
            .bind(in_scope)
            .bind(assigned)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

async fn assign_inbox_sequences(
    tx: &mut SqliteConnection,
    in_scope: &str,
    agent: &Option<String>,
    session: &Option<String>,
) -> StoreResult<()> {
    const BATCH: i64 = 1000;
    sqlx::query("UPDATE scopes SET inbox_seq = inbox_seq WHERE id = ?1")
        .bind(in_scope)
        .execute(&mut *tx)
        .await?;
    let start: i64 = sqlx::query_scalar("SELECT inbox_seq FROM scopes WHERE id = ?1")
        .bind(in_scope)
        .fetch_one(&mut *tx)
        .await?;
    let assigned = sqlx::query(concat!(
        "WITH candidates AS MATERIALIZED (
             SELECT r.rowid AS rid,
                    ROW_NUMBER() OVER (ORDER BY m.seq, r.rowid) AS ordinal
               FROM message_recipients r JOIN messages m
                 ON m.scope_id = ?1 AND m.id = r.message_id
              WHERE r.scope_id = ?1 AND r.inbox_seq IS NULL AND r.acked_at IS NULL AND ",
        inbox_rows!(),
        " ORDER BY m.seq LIMIT ?5
         )
         UPDATE message_recipients
            SET inbox_seq = ?4 + (SELECT c.ordinal FROM candidates c
                                  WHERE c.rid = message_recipients.rowid)
          WHERE scope_id = ?1 AND rowid IN (SELECT rid FROM candidates)"
    ))
    .bind(in_scope)
    .bind(agent)
    .bind(session)
    .bind(start)
    .bind(BATCH)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    if assigned > 0 {
        sqlx::query("UPDATE scopes SET inbox_seq = inbox_seq + ?2 WHERE id = ?1")
            .bind(in_scope)
            .bind(assigned)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}
