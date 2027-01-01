//! Messages, inboxes and receipts.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{
    Actor, Address, AgentId, Importance, InboxItem, Message, MessageId, MessageKind, ProjectId,
    SessionId, TaskId, TokenId,
};
use crate::store::{
    AttentionThresholds, ConversationItem, DirectChatMessage, HumanUnread, InboxFilter,
    MessageReceipt, PusherNoteRequest, Recipient, StoreError, StoreResult, options_from,
};

use super::PostgresStore;
use super::common::{begin, insert_message, materialize_for, opt_id, parse_text, task_mail_seq};
use super::scoped_pool::ScopedPool;

/// Message columns (alias `m`) as a literal, so queries stay static SQL.
macro_rules! message_cols {
    () => {
        "m.id, m.project_id, m.from_agent_id, m.from_session_id, m.to_kind, m.to_id, m.task_id,
         m.subject, m.body, m.importance, m.reply_to, m.created_at, m.kind, m.options"
    };
}

/// Recipient rows belonging to `$1` agent / `$2` session: the agent's own rows, or the
/// session's. For the human both are NULL, which matches only the human's rows.
macro_rules! owned_rows {
    () => {
        "((recipient_session_id IS NULL
           AND (recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                OR recipient_agent_id IN
                   (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = $2::uuid))"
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
            " AND (r.recipient_session_id IS NOT NULL
                   OR m.from_agent_id IS DISTINCT FROM r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS DISTINCT FROM r.recipient_agent_id
                     AND (r2.recipient_agent_id = $1::uuid
                          OR (r.recipient_agent_id IS DISTINCT FROM $1::uuid
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))))"
        )
    };
}

fn message_from(row: &PgRow) -> StoreResult<Message> {
    Ok(Message {
        id: row.try_get::<Uuid, _>("id")?.into(),
        project_id: opt_id(row, "project_id")?,
        from: Actor::from_ids(
            opt_id(row, "from_agent_id")?,
            opt_id(row, "from_session_id")?,
        ),
        to: Address::from_columns(row.try_get("to_kind")?, row.try_get("to_id")?)
            .map_err(StoreError::Corrupt)?,
        subject: row.try_get("subject")?,
        body: row.try_get("body")?,
        importance: parse_text(row.try_get("importance")?)?,
        task_id: opt_id(row, "task_id")?,
        reply_to: opt_id(row, "reply_to")?,
        created_at: row.try_get("created_at")?,
        kind: parse_text(row.try_get("kind")?)?,
        options: options_from(row.try_get("options")?)?,
    })
}

/// `(agent, session)` bind values of a recipient.
fn recipient_binds(to: Recipient) -> (Option<Uuid>, Option<Uuid>) {
    let (agent, session) = to.ids();
    (agent.map(|a| a.as_uuid()), session.map(|s| s.as_uuid()))
}

/// Gives the recipient a row for every project / task message now due to it. The human's
/// rows are all written at send time (`insert_message`), so it has nothing to materialise.
async fn materialize(conn: &mut PgConnection, to: Recipient) -> StoreResult<()> {
    match to {
        Recipient::Human => Ok(()),
        Recipient::Agent { agent, .. } => materialize_for(conn, Some(agent.as_uuid())).await,
    }
}

/// The human's open rows (alias `r`), joined to their messages (alias `m`): literally the
/// predicate of the partial index `message_recipients_human_open`, so the planner can use it.
/// The scope filter repeats the row-level security policy so the index's leading column is
/// matched even for a role the policy does not apply to.
macro_rules! human_open_rows {
    () => {
        " FROM message_recipients r
          JOIN messages m ON m.scope_id = r.scope_id AND m.id = r.message_id
         WHERE r.scope_id = axl_current_scope() AND r.recipient_agent_id IS NULL
           AND r.recipient_session_id IS NULL AND r.acked_at IS NULL"
    };
}

/// `Store::open_owner_mail` on the caller's connection.
pub(super) async fn open_owner_mail_in(
    conn: &mut PgConnection,
    task: TaskId,
) -> StoreResult<Vec<Message>> {
    sqlx::query(concat!(
        "SELECT ",
        message_cols!(),
        human_open_rows!(),
        " AND m.task_id = $1 AND m.kind <> 'plan' AND m.from_agent_id IS NOT NULL
         ORDER BY m.created_at, m.id"
    ))
    .bind(task.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(message_from)
    .collect()
}

/// `inbox`'s rows for the human (binds as `inbox`'s; `$1`, `$2` NULL): `inbox_rows` for the
/// human is its open rows of mail an agent sent. The rows with a sequence are walked in
/// `message_recipients_human_open_seq` order up to the limit, then (only under a filter, as
/// for an agent) the rows still without one by message, so a long unread list is never sorted.
macro_rules! human_picked_sql {
    () => {
        concat!(
            "SELECT * FROM (",
            human_picked_part!("r.inbox_seq IS NOT NULL", "r.inbox_seq"),
            " UNION ALL ",
            human_picked_part!(
                "r.inbox_seq IS NULL AND ($3::uuid IS NOT NULL OR $4::uuid IS NOT NULL
                   OR $5::text IS NOT NULL OR $8::bigint IS NOT NULL)",
                "m.seq"
            ),
            ") u WHERE $1::uuid IS NULL AND $2::uuid IS NULL
              ORDER BY u.inbox_seq NULLS LAST, u.message_seq LIMIT $6"
        )
    };
}

/// One half of `human_picked_sql`: the human's open rows where `$seq`, by `$order`.
macro_rules! human_picked_part {
    ($seq:literal, $order:literal) => {
        concat!(
            "(SELECT r.ctid AS rid, r.inbox_seq, m.seq AS message_seq",
            human_open_rows!(),
            " AND m.from_agent_id IS NOT NULL AND ",
            $seq,
            " AND ($3::uuid IS NULL OR m.project_id = $3)
              AND ($4::uuid IS NULL OR m.task_id = $4)
              AND ($5::text IS NULL OR m.importance = $5)
              AND ($8::bigint IS NULL
                   OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                      >= $8)
              AND ($9::uuid IS NULL OR r.inbox_seq IS NULL OR r.inbox_seq > COALESCE((
                   SELECT r.inbox_seq FROM message_recipients r
                     JOIN messages m ON m.scope_id = r.scope_id AND m.id = r.message_id
                    WHERE r.scope_id = axl_current_scope() AND r.recipient_agent_id IS NULL
                      AND r.recipient_session_id IS NULL AND m.from_agent_id IS NOT NULL
                      AND m.id = $9::uuid AND r.inbox_seq IS NOT NULL LIMIT 1), 0))
             ORDER BY ",
            $order,
            " LIMIT $6)"
        )
    };
}

/// `unread_count` for the human (`$1` importance or NULL): its open rows of mail an agent sent.
fn human_unread_sql() -> &'static str {
    concat!(
        "SELECT COUNT(*)",
        human_open_rows!(),
        " AND m.from_agent_id IS NOT NULL AND ($1::text IS NULL OR m.importance = $1)"
    )
}

/// `human_attention`: `$1` limit, `$2` thresholds (`AttentionThresholds::to_json`: the
/// message's live project's rank, else `*`), `$3` snooze mode (0 every message, 1 those whose
/// Reply card is not snoozed at `$4`, 2 only those whose card is).
fn human_attention_sql() -> &'static str {
    concat!(
        "SELECT ",
        message_cols!(),
        human_open_rows!(),
        " AND ((CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                  >= COALESCE(
                      ($2::jsonb ->> (SELECT COALESCE(p.merged_into, p.id)::text
                                        FROM projects p WHERE p.id = m.project_id))::bigint,
                      ($2::jsonb ->> '*')::bigint)
                OR m.options IS NOT NULL)
           AND m.kind <> 'plan'
           AND ($3::bigint = 0 OR ($3::bigint = 2) = EXISTS (
                    SELECT 1 FROM needs_you_hides h
                     WHERE h.card_key = 'reply:' || m.id::text
                       AND (h.until IS NULL OR h.until > $4::timestamptz)))
         ORDER BY m.seq LIMIT $1"
    )
}

/// `human_attention_split`: `$1` per-bucket limit, `$2` thresholds and `$3` now. Rank each
/// snooze bucket after evaluating the common candidate set once.
fn human_attention_split_sql() -> &'static str {
    concat!(
        "WITH candidates AS MATERIALIZED (
             SELECT m.seq, ",
        message_cols!(),
        ", EXISTS (
                 SELECT 1 FROM needs_you_hides h
                  WHERE h.card_key = 'reply:' || m.id::text
                    AND (h.until IS NULL OR h.until > $3)
             ) AS snoozed",
        human_open_rows!(),
        " AND ((CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                   >= COALESCE(
                       ($2::jsonb ->> (SELECT COALESCE(p.merged_into, p.id)::text
                                         FROM projects p WHERE p.id = m.project_id))::bigint,
                       ($2::jsonb ->> '*')::bigint)
                 OR m.options IS NOT NULL)
            AND m.kind <> 'plan'
         ), ranked AS (
             SELECT candidates.*,
                    ROW_NUMBER() OVER (PARTITION BY snoozed ORDER BY seq) AS bucket_rank
               FROM candidates
         )
         SELECT * FROM ranked WHERE bucket_rank <= $1 ORDER BY snoozed, seq"
    )
}

/// `urgent_attention_tasks`: the tasks of the human's open urgent rows, each once.
fn urgent_attention_tasks_sql() -> &'static str {
    concat!(
        "SELECT DISTINCT m.task_id",
        human_open_rows!(),
        " AND m.importance = 'urgent' AND m.kind <> 'plan' AND m.task_id IS NOT NULL
         ORDER BY m.task_id"
    )
}

/// Runs an `UPDATE` (binds `$1` agent, `$2` session, `$3` now, `$4` message ids) on the
/// recipient's rows after materialising them; returns the rows changed.
async fn update_owned(
    db: &ScopedPool,
    to: Recipient,
    ids: &[MessageId],
    now: OffsetDateTime,
    sql: &'static str,
) -> StoreResult<u64> {
    let (agent, session) = recipient_binds(to);
    let ids: Vec<Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
    let mut tx = begin(db).await?;
    materialize(&mut tx, to).await?;
    let changed = sqlx::query(sql)
        .bind(agent)
        .bind(session)
        .bind(now)
        .bind(&ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(changed)
}

fn count(n: i64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

async fn assign_inbox_sequences(
    tx: &mut PgConnection,
    agent: Option<Uuid>,
    session: Option<Uuid>,
    human: bool,
) -> StoreResult<()> {
    const BATCH: i64 = 1000;
    // Keep this lock through the caller's SELECT and commit. A message row committed after
    // the assignment query remains unsequenced and will be appended on the next poll.
    let start: i64 = sqlx::query_scalar(
        "SELECT inbox_seq FROM scopes WHERE id = axl_current_scope() FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    macro_rules! assign_sql {
        ($rows:expr) => {
            concat!(
                "WITH candidates AS MATERIALIZED (
             SELECT r.ctid AS rid,
                    ROW_NUMBER() OVER (ORDER BY m.seq, r.ctid) AS ordinal",
                $rows,
                " AND r.inbox_seq IS NULL ORDER BY m.seq LIMIT $3
         )
         UPDATE message_recipients AS r
            SET inbox_seq = $4 + (SELECT c.ordinal FROM candidates c
                                  WHERE c.rid = r.ctid)
          WHERE r.ctid IN (SELECT rid FROM candidates)"
            )
        };
    }
    // The human's rows (`$1`, `$2` NULL) through `message_recipients_human_open_seq`.
    let sql = if human {
        assign_sql!(concat!(
            human_open_rows!(),
            " AND m.from_agent_id IS NOT NULL AND $1::uuid IS NULL AND $2::uuid IS NULL"
        ))
    } else {
        assign_sql!(concat!(
            " FROM message_recipients r JOIN messages m ON m.id = r.message_id
              WHERE r.scope_id = axl_current_scope() AND r.acked_at IS NULL AND ",
            inbox_rows!()
        ))
    };
    let assigned = sqlx::query(sql)
        .bind(agent)
        .bind(session)
        .bind(BATCH)
        .bind(start)
        .execute(&mut *tx)
        .await?
        .rows_affected() as i64;
    if assigned > 0 {
        sqlx::query("UPDATE scopes SET inbox_seq = inbox_seq + $1 WHERE id = axl_current_scope()")
            .bind(assigned)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

impl PostgresStore {
    pub(super) async fn insert_free_pusher_note(
        &self,
        req: &PusherNoteRequest,
    ) -> StoreResult<Option<Message>> {
        let mut tx = begin(&self.db).await?;
        let eligible = sqlx::query(
            "SELECT f.id
               FROM tasks f
                JOIN task_prs pr ON pr.task_id = $2 AND pr.repo = $3 AND pr.number = $4
                JOIN tasks p ON p.id = pr.task_id
                WHERE f.id = $1 AND f.created_by_agent_id IS NULL
                  AND f.parent_id IS NOT NULL
                  AND right(f.body, length($6)) = $6
                  AND (pr.task_id = f.parent_id OR EXISTS
                       (SELECT 1 FROM tasks sibling WHERE sibling.id = pr.task_id
                          AND sibling.parent_id = f.parent_id))
                  AND NOT (f.status = 'claimed' AND COALESCE(f.lease_expires_at > $5, false)
                           AND f.owner_agent_id IS NOT NULL AND f.owner_session_id IS NOT NULL
                           AND f.owner_session_id IS DISTINCT FROM p.owner_session_id)
                FOR UPDATE OF f, p, pr",
        )
        .bind(req.followup_id.as_uuid())
        .bind(req.pr_task_id.as_uuid())
        .bind(&req.repo)
        .bind(req.number)
        .bind(req.now)
        .bind(&req.terminal_tag)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if !eligible {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, &req.message, None).await?;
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
        let mut tx = begin(&self.db).await?;
        let session_exists: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE")
                .bind(session.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        if session_exists.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        let locked = sqlx::query_scalar::<_, Uuid>(
            "SELECT t.id FROM tasks t JOIN sessions s ON s.id = t.owner_session_id
              WHERE s.id = $1 AND t.id = ANY($2) AND t.owner_agent_id = s.agent_id
                AND t.status = 'claimed' AND t.created_at <= $3
              FOR UPDATE OF t",
        )
        .bind(session.as_uuid())
        .bind(candidates.iter().map(|t| t.as_uuid()).collect::<Vec<_>>())
        .bind(busy_since)
        .fetch_all(&mut *tx)
        .await?;
        if locked.len() != candidates.len() {
            tx.rollback().await?;
            return Ok(None);
        }
        let claimed = sqlx::query(
            "INSERT INTO turn_reminders (scope_id, session_id, busy_since, sent_at)
             SELECT axl_current_scope(), $1, $2, $3
              WHERE NOT EXISTS (SELECT 1 FROM tasks t JOIN sessions s ON s.id = t.owner_session_id
                WHERE s.id = $1 AND t.id = ANY($4) AND (
                  t.owner_agent_id <> s.agent_id OR t.status <> 'claimed' OR t.created_at > $2
                  OR EXISTS (SELECT 1 FROM task_events e WHERE e.task_id = t.id AND e.created_at > $2
                    AND ((e.actor_agent_id = s.agent_id AND e.actor_session_id = s.id
                          AND e.kind IN ('claimed','blocked','review','done','cancelled','released'))
                      OR e.kind IN ('pr_linked','pr_relinked','pr_unlinked','pr_paths','stage_reached')))
                  OR EXISTS (SELECT 1 FROM messages m WHERE m.task_id = t.id
                    AND m.from_agent_id = s.agent_id AND m.from_session_id = s.id
                    AND m.created_at > $2 AND m.kind = 'message')))
             ON CONFLICT (scope_id, session_id) DO UPDATE
                SET busy_since = EXCLUDED.busy_since, sent_at = EXCLUDED.sent_at
              WHERE turn_reminders.busy_since <> EXCLUDED.busy_since
                AND turn_reminders.sent_at <= $5",
        )
        .bind(session.as_uuid())
        .bind(busy_since)
        .bind(now)
        .bind(candidates.iter().map(|t| t.as_uuid()).collect::<Vec<_>>())
        .bind(now - time::Duration::minutes(cooldown_minutes.into()))
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(None);
        }
        let stored = insert_message(&mut tx, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        let mut tx = begin(&self.db).await?;
        let stored = insert_message(&mut tx, message, token).await?;
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn insert_message_once(
        &self,
        message: &Message,
    ) -> StoreResult<Option<Message>> {
        let mut tx = begin(&self.db).await?;
        // The task row's lock serializes every check-and-insert into its thread, on every
        // replica.
        sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE")
            .bind(message.task_id.map(|t| t.as_uuid()))
            .execute(&mut *tx)
            .await?;
        let there: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE task_id = $1 AND subject = $2)",
        )
        .bind(message.task_id.map(|t| t.as_uuid()))
        .bind(message.subject.as_deref())
        .fetch_one(&mut *tx)
        .await?;
        if there {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_request_reply(
        &self,
        message: &Message,
        version: i64,
    ) -> StoreResult<Option<Message>> {
        let mut tx = begin(&self.db).await?;
        // The task row's lock orders the check before any decision on it, on every replica.
        let pending: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM tasks WHERE id = $1 AND status = 'requested' AND version = $2
                FOR UPDATE",
        )
        .bind(message.task_id.map(|t| t.as_uuid()))
        .bind(version)
        .fetch_optional(&mut *tx)
        .await?;
        if pending.is_none() {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, message, None).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        let mut tx = begin(&self.db).await?;
        let stored = insert_message(&mut tx, message, None).await?;
        if let Some(original) = message.reply_to {
            sqlx::query(
                "UPDATE message_recipients
                    SET acked_at = $1, delivered_at = COALESCE(delivered_at, $1),
                        read_at = COALESCE(read_at, $1)
                  WHERE message_id = $2 AND recipient_agent_id IS NULL
                    AND recipient_session_id IS NULL AND acked_at IS NULL",
            )
            .bind(now)
            .bind(original.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        let archived = sqlx::query(
            "UPDATE message_recipients
                SET acked_at = $1, delivered_at = COALESCE(delivered_at, $1), settled_note = $3
              WHERE message_id = $2 AND recipient_agent_id IS NULL
                AND recipient_session_id IS NULL AND acked_at IS NULL",
        )
        .bind(now)
        .bind(original.as_uuid())
        .bind(&message.body)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if archived == 0 {
            return Ok(None);
        }
        let stored = insert_message(&mut tx, message, token).await?;
        tx.commit().await?;
        Ok(Some(stored))
    }

    pub(super) async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.id = $1"
        ))
        .bind(id.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        materialize(&mut tx, to).await?;
        let human = to == Recipient::Human;
        assign_inbox_sequences(&mut tx, agent, session, human).await?;
        // Stamp first delivery and read the rows back in one statement: the CTE picks the
        // rows, the UPDATE stamps the unstamped ones, and the join returns every picked row.
        macro_rules! inbox_sql {
            ($picked:expr) => {
                concat!(
                    "WITH picked AS (",
                    $picked,
                    "),
             stamped AS (
                 UPDATE message_recipients r SET delivered_at = $7
                   FROM picked p WHERE r.ctid = p.rid AND r.delivered_at IS NULL
                 RETURNING r.message_id
             )
             SELECT ",
                    message_cols!(),
                    ", COALESCE(r.delivered_at, $7) AS r_delivered_at, r.read_at AS r_read_at
               FROM picked p
               JOIN message_recipients r ON r.ctid = p.rid
               JOIN messages m ON m.id = r.message_id
              ORDER BY p.inbox_seq NULLS LAST, p.message_seq"
                )
            };
        }
        let sql = if human {
            inbox_sql!(human_picked_sql!())
        } else {
            inbox_sql!(concat!(
                "SELECT r.ctid AS rid, r.inbox_seq, m.seq AS message_seq FROM message_recipients r
                   JOIN messages m ON m.id = r.message_id
                  WHERE r.acked_at IS NULL
                    AND (r.inbox_seq IS NOT NULL OR (r.inbox_seq IS NULL
                         AND ($3::uuid IS NOT NULL OR $4::uuid IS NOT NULL
                              OR $5::text IS NOT NULL OR $8::bigint IS NOT NULL))) AND ",
                inbox_rows!(),
                "     AND ($3::uuid IS NULL OR m.project_id = $3)
                  AND ($4::uuid IS NULL OR m.task_id = $4)
                  AND ($5::text IS NULL OR m.importance = $5)
                  AND ($8::bigint IS NULL
                       OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                          >= $8)
                  AND ($9::uuid IS NULL OR r.inbox_seq IS NULL OR r.inbox_seq > COALESCE((
                       SELECT r.inbox_seq FROM messages m
                        JOIN message_recipients r ON r.message_id = m.id
                       WHERE m.scope_id = axl_current_scope() AND m.id = $9::uuid
                         AND r.inbox_seq IS NOT NULL AND ",
                inbox_rows!(),
                " LIMIT 1
                  ), 0))
                  ORDER BY r.inbox_seq NULLS LAST, m.seq LIMIT $6"
            ))
        };
        let rows = sqlx::query(sql)
            .bind(agent)
            .bind(session)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.task.map(|t| t.as_uuid()))
            .bind(filter.importance.map(|i| i.as_str()))
            .bind(filter.limit.map(i64::from))
            .bind(now)
            .bind(filter.min_importance.map(|i| i.rank()))
            .bind(filter.after.map(|id| id.as_uuid()))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(InboxItem {
                    message: message_from(row)?,
                    delivered_at: row.try_get("r_delivered_at")?,
                    read_at: row.try_get("r_read_at")?,
                })
            })
            .collect()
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
                    SET acked_at = $3, acked_by_session_id = $2::uuid,
                        delivered_at = COALESCE(delivered_at, $3)
                  WHERE message_id = ANY($4) AND acked_at IS NULL AND ",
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
                    SET read_at = $3, delivered_at = COALESCE(delivered_at, $3)
                  WHERE message_id = ANY($4) AND read_at IS NULL AND ",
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
                .bind(importance.map(|i| i.as_str()))
                .fetch_one(&mut *self.db.read().await?)
                .await?;
            return Ok(n as u64);
        }
        let (agent, session) = recipient_binds(to);
        let mut conn = self.db.read().await?;
        let watermark = task_mail_seq(&mut conn, agent).await?;
        let n: i64 = sqlx::query_scalar(concat!(
            "SELECT (SELECT COUNT(*) FROM message_recipients r
                     JOIN messages m ON m.id = r.message_id
                     WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND ($3::text IS NULL OR m.importance = $3)) + (SELECT COUNT(*) FROM ",
            pending_messages!("$4"),
            " AND ($3::text IS NULL OR m.importance = $3))"
        ))
        .bind(agent)
        .bind(session)
        .bind(importance.map(|i| i.as_str()))
        .bind(watermark)
        .fetch_one(&mut *conn)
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
              AND m.seq > COALESCE((SELECT c.seq FROM messages c WHERE c.id = $3), 0)
             ORDER BY m.seq"
        ))
        .bind(agent)
        .bind(session)
        .bind(after.map(|a| a.as_uuid()))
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
            " FROM messages m
             WHERE m.search @@ plainto_tsquery('simple', $1)
               AND ($2::uuid IS NULL OR m.project_id = $2)
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(query)
        .bind(project.map(|p| p.as_uuid()))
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
            " FROM messages m WHERE m.task_id = $1 ORDER BY m.seq"
        ))
        .bind(task.as_uuid())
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
        let ids: Vec<Uuid> = ids.iter().map(|t| t.as_uuid()).collect();
        sqlx::query(concat!(
            "SELECT DISTINCT ON (m.task_id) ",
            message_cols!(),
            " FROM messages m WHERE m.task_id = ANY($1) AND m.kind = $2
             ORDER BY m.task_id, m.seq DESC"
        ))
        .bind(&ids)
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
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.task_id = $1
               AND ($2::uuid IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = $2))
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(task.as_uuid())
        .bind(before.map(|b| b.as_uuid()))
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
             WHERE ($1::uuid IS NULL OR m.project_id = $1)
               AND ($2::uuid IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = $2))
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(project.map(|p| p.as_uuid()))
        .bind(before.map(|b| b.as_uuid()))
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
            .bind(i64::from(limit))
            .bind(min.to_json())
            .bind(now)
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        let (mut shown, mut snoozed) = (Vec::new(), Vec::new());
        for row in &rows {
            let message = message_from(row)?;
            if row.try_get::<bool, _>("snoozed")? {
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
            .bind(i64::from(limit))
            .bind(min.to_json())
            .bind(snoozed)
            .bind(now)
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(message_from)
            .collect()
    }

    pub(super) async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        sqlx::query(urgent_attention_tasks_sql())
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok(row.try_get::<Uuid, _>("task_id")?.into()))
            .collect()
    }

    pub(super) async fn conversation(
        &self,
        agent: Option<AgentId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<ConversationItem>> {
        // shortcut: walks messages newest first and filters (no index on the sender); fine
        // for a page, add one if chat reads show up in the store timings. The read state
        // comes from the message's own recipient rows (the human's, else the agent's).
        let rows = sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            ", COALESCE(m.from_agent_id, m.to_id) AS conv_agent,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.message_id = m.id
                          AND r.recipient_agent_id IS NULL AND r.recipient_session_id IS NULL
                          AND r.read_at IS NULL AND r.acked_at IS NULL) AS unread,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.message_id = m.id AND r.recipient_agent_id IS NOT NULL
                          AND r.delivered_at IS NOT NULL) AS delivered,
               EXISTS (SELECT 1 FROM message_recipients r
                        WHERE r.message_id = m.id AND r.recipient_agent_id IS NOT NULL
                          AND r.acked_at IS NOT NULL) AS acked,
               (SELECT r.settled_note FROM message_recipients r
                 WHERE r.message_id = m.id
                   AND r.recipient_agent_id IS NULL AND r.recipient_session_id IS NULL
                 LIMIT 1) AS settled
             FROM messages m
             WHERE ((m.to_kind = 'human' AND m.from_agent_id IS NOT NULL
                     AND ($1::uuid IS NULL OR m.from_agent_id = $1))
                    OR (m.to_kind = 'agent' AND m.from_agent_id IS NULL
                        AND ($1::uuid IS NULL OR m.to_id = $1)))
               AND ($2::uuid IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = $2))
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(agent.map(|a| a.as_uuid()))
        .bind(before.map(|b| b.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ConversationItem {
                    message: message_from(row)?,
                    agent: row.try_get::<Uuid, _>("conv_agent")?.into(),
                    unread: row.try_get("unread")?,
                    delivered: row.try_get("delivered")?,
                    acked: row.try_get("acked")?,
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
                  JOIN agents a ON a.id = COALESCE(m.from_agent_id, m.to_id)
                 WHERE m.kind = 'message' AND m.task_id IS NULL
                   AND ((m.to_kind = 'human' AND m.from_agent_id IS NOT NULL
                         AND m.from_session_id IS NOT NULL)
                     OR (m.to_kind = 'agent' AND m.from_agent_id IS NULL
                         AND m.from_session_id IS NULL))
                   AND ($1::uuid IS NULL OR a.id = $1)
             )
             SELECT id, subject, body, created_at, from_agent, agent_id, project_id, host, harness
               FROM direct
              WHERE $2::uuid IS NULL OR seq < (SELECT seq FROM direct WHERE id = $2)
              ORDER BY seq DESC LIMIT $3",
        )
        .bind(agent.map(|a| a.as_uuid()))
        .bind(before.map(|b| b.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(DirectChatMessage {
                    id: row.try_get::<Uuid, _>("id")?.into(),
                    agent_id: row.try_get::<Uuid, _>("agent_id")?.into(),
                    project_id: opt_id(row, "project_id")?,
                    host: row.try_get("host")?,
                    harness: row.try_get("harness")?,
                    from_agent: row.try_get("from_agent")?,
                    subject: row.try_get("subject")?,
                    body: row.try_get("body")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn human_unread_counts(&self) -> StoreResult<HumanUnread> {
        let (open, chat): (i64, i64) = sqlx::query_as(concat!(
            "SELECT COUNT(*),
                    COUNT(*) FILTER (WHERE r.read_at IS NULL AND m.to_kind = 'human')",
            human_open_rows!(),
            " AND m.from_agent_id IS NOT NULL"
        ))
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
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query(
                "SELECT COUNT(*) AS n_rows, COUNT(delivered_at) AS n_delivered,
                        COUNT(read_at) AS n_read,
                        EXISTS (SELECT 1 FROM messages r WHERE r.reply_to = $1) AS replied
                 FROM message_recipients WHERE message_id = $1",
            )
            .bind(id.as_uuid())
            .fetch_one(&mut *self.db.read().await?)
            .await?;
            out.push(MessageReceipt {
                id: *id,
                recipients: count(row.try_get("n_rows")?),
                delivered: count(row.try_get("n_delivered")?),
                read: count(row.try_get("n_read")?),
                replied: row.try_get("replied")?,
            });
        }
        Ok(out)
    }
}
