//! Messages, inboxes and receipts.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{
    Actor, Address, Importance, InboxItem, Message, MessageId, ProjectId, TaskId, TokenId,
};
use crate::store::{
    AttentionThresholds, InboxFilter, MessageReceipt, Recipient, StoreError, StoreResult,
    options_from,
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

/// Recipient rows (alias-free, so usable in `UPDATE`) belonging to `?1` agent / `?2` session:
/// the agent's own rows, or the session's. For the human both are NULL, which matches only
/// the human's rows.
macro_rules! owned_rows {
    () => {
        "((recipient_session_id IS NULL
           AND (recipient_agent_id IS ?1
                OR recipient_agent_id IN (SELECT f.id FROM agents f WHERE f.merged_into = ?1)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = ?2))"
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
            " AND (r.recipient_session_id IS NOT NULL OR m.from_agent_id IS NOT r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS NOT r.recipient_agent_id
                     AND (r2.recipient_agent_id = ?1
                          OR (r.recipient_agent_id IS NOT ?1
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f WHERE f.merged_into = ?1)))))"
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

/// Gives the recipient a row for every project / task message now due to it.
async fn materialize(conn: &mut SqliteConnection, to: Recipient) -> StoreResult<()> {
    let (agent, _) = recipient_binds(to);
    materialize_for(conn, agent.as_deref()).await
}

/// Runs a per-id `UPDATE` (binds `?1` agent, `?2` session, `?3` now, `?4` message id) on the
/// recipient's rows after materialising them; returns the rows changed.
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
    materialize(&mut tx, to).await?;
    let mut changed = 0;
    for id in ids {
        changed += sqlx::query(sql)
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
                    SET acked_at = ?1, delivered_at = COALESCE(delivered_at, ?1),
                        read_at = COALESCE(read_at, ?1)
                  WHERE message_id = ?2 AND recipient_agent_id IS NULL
                    AND recipient_session_id IS NULL AND acked_at IS NULL",
            )
            .bind(ts::enc(now))
            .bind(original.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.id = ?"
        ))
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
        let (agent, session) = recipient_binds(to);
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        materialize(&mut tx, to).await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            ", r.rowid AS r_rowid, r.delivered_at AS r_delivered_at, r.read_at AS r_read_at
             FROM message_recipients r JOIN messages m ON m.id = r.message_id
             WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND (?3 IS NULL OR m.project_id = ?3)
              AND (?4 IS NULL OR m.task_id = ?4)
              AND (?5 IS NULL OR m.importance = ?5)
              AND (?7 IS NULL
                   OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                      >= ?7)
             ORDER BY m.seq LIMIT ?6"
        ))
        .bind(&agent)
        .bind(&session)
        .bind(filter.project.map(|p| p.to_string()))
        .bind(filter.task.map(|t| t.to_string()))
        .bind(filter.importance.map(|i| i.as_str()))
        .bind(filter.limit.map_or(-1, i64::from))
        .bind(filter.min_importance.map(|i| i.rank()))
        .fetch_all(&mut *tx)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in &rows {
            let delivered: Option<&str> = row.try_get("r_delivered_at")?;
            let delivered_at = match delivered {
                Some(t) => ts::dec(t)?,
                None => {
                    sqlx::query("UPDATE message_recipients SET delivered_at = ? WHERE rowid = ?")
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
                    SET acked_at = ?3, acked_by_session_id = ?2,
                        delivered_at = COALESCE(delivered_at, ?3)
                  WHERE message_id = ?4 AND acked_at IS NULL AND ",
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
                    SET read_at = ?3, delivered_at = COALESCE(delivered_at, ?3)
                  WHERE message_id = ?4 AND read_at IS NULL AND ",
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
        let (agent, session) = recipient_binds(to);
        let n: i64 = sqlx::query_scalar(concat!(
            "SELECT (SELECT COUNT(*) FROM message_recipients r
                     JOIN messages m ON m.id = r.message_id
                     WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND (?3 IS NULL OR m.importance = ?3)) + (SELECT COUNT(*) FROM messages m WHERE ",
            pending_messages!(),
            " AND (?3 IS NULL OR m.importance = ?3))"
        ))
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
            " FROM message_recipients r JOIN messages m ON m.id = r.message_id
             WHERE r.acked_at IS NULL AND r.delivered_at IS NULL AND ",
            inbox_rows!(),
            " AND m.to_kind IN ('agent', 'session')
              AND m.seq > COALESCE((SELECT c.seq FROM messages c WHERE c.id = ?3), 0)
             ORDER BY m.seq"
        ))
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
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages_fts JOIN messages m ON m.seq = messages_fts.rowid
             WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR m.project_id = ?2)
             ORDER BY m.seq DESC LIMIT ?3"
        ))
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
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.task_id = ? ORDER BY m.seq"
        ))
        .bind(task.to_string())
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
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.task_id = ?1
               AND (?2 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = ?2))
             ORDER BY m.seq DESC LIMIT ?3"
        ))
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
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE (?1 IS NULL OR m.project_id = ?1)
               AND (?2 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = ?2))
             ORDER BY m.seq DESC LIMIT ?3"
        ))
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
        Ok((
            self.attention(limit, min, 1, Some(now)).await?,
            self.attention(limit, min, 2, Some(now)).await?,
        ))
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
        // `?3` is `AttentionThresholds::to_json`: the message's (live) project's rank, else `*`.
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE ((CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                      >= COALESCE(
                          json_extract(?3, '$.\"' || (SELECT COALESCE(p.merged_into, p.id)
                                                         FROM projects p
                                                        WHERE p.id = m.project_id) || '\"'),
                          json_extract(?3, '$.\"*\"'))
                    OR m.options IS NOT NULL)
               AND m.kind <> 'plan'
               AND (EXISTS (SELECT 1 FROM message_recipients r
                            WHERE r.message_id = m.id AND r.recipient_agent_id IS NULL
                              AND r.recipient_session_id IS NULL AND r.acked_at IS NULL)
                    OR (",
            pending_messages!(),
            "))
               AND (?4 = 0 OR (?4 = 2) = EXISTS (
                        SELECT 1 FROM needs_you_hides h
                         WHERE h.card_key = 'reply:' || m.id
                           AND (h.until IS NULL OR h.until > ?5)))
             ORDER BY m.seq LIMIT ?2"
        ))
        .bind(Option::<String>::None)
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
        sqlx::query(concat!(
            "SELECT DISTINCT m.task_id FROM messages m
             WHERE m.importance = 'urgent' AND m.kind <> 'plan' AND m.task_id IS NOT NULL
               AND (EXISTS (SELECT 1 FROM message_recipients r
                            WHERE r.message_id = m.id AND r.recipient_agent_id IS NULL
                              AND r.recipient_session_id IS NULL AND r.acked_at IS NULL)
                    OR (",
            pending_messages!(),
            "))
             ORDER BY m.task_id"
        ))
        .bind(Option::<String>::None)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| uuid_of(row.try_get("task_id")?))
        .collect()
    }

    pub(super) async fn message_receipts(
        &self,
        ids: &[MessageId],
    ) -> StoreResult<Vec<MessageReceipt>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query(
                "SELECT COUNT(*) AS n_rows, COUNT(delivered_at) AS n_delivered,
                        COUNT(read_at) AS n_read,
                        EXISTS (SELECT 1 FROM messages r WHERE r.reply_to = ?1) AS replied
                 FROM message_recipients WHERE message_id = ?1",
            )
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
