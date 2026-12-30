-- Task-mail watermark: `agents.task_mail_seq` bounds the pending-mail scan (the
-- `pending_messages!` macro) over threads of closed (done or cancelled) tasks to messages
-- after it; live tasks' threads are still read in full. 0, the default, reads everything,
-- as before. `materialize_for` advances it. The partial indexes drive the two task arms:
-- task messages by seq (closed threads after the watermark), and live tasks by owner and
-- by creator (live threads in full). Additive only. Kept in step with
-- migrations/postgres/202612301025_task_mail_watermark.sql.
ALTER TABLE agents ADD COLUMN task_mail_seq INTEGER NOT NULL DEFAULT 0;
CREATE INDEX messages_task_seq ON messages (scope_id, seq) WHERE to_kind = 'task';
CREATE INDEX tasks_live_owner_agent ON tasks (scope_id, owner_agent_id)
    WHERE status NOT IN ('done', 'cancelled');
CREATE INDEX tasks_live_creator_agent ON tasks (scope_id, created_by_agent_id)
    WHERE status NOT IN ('done', 'cancelled');
