-- Kept in step with migrations/sqlite/202612110520_human_receipts.sql.
--
-- The human's receipt rows (`recipient_agent_id` and `recipient_session_id` both NULL) for
-- agent posts in the threads of tasks the human created are written at send time from here
-- on, in the same transaction as the message (`insert_message`). Before, they were created
-- lazily when the human's inbox was read or acked, so every unread count and Needs you read
-- also had to find the posts that had no row yet: a scan of every message on every page.
--
-- 1. Every such post that has no human row yet gets one (unacked), exactly the messages the
--    store's pending rule listed for the human: task-addressed, sent by an agent, in a thread
--    whose task has no agent creator. Row-level security is forced on these tables, so the
--    backfill binds each scope in turn (and none afterwards).
-- 2. A partial index of the human's open rows: the unread count, Needs you and the urgent
--    task list read it instead of scanning `messages`. Plain `CREATE INDEX` (a SHARE lock
--    while it builds), before the server serves; `lock_timeout` turns a wait behind a long
--    writer into an error instead of a queue.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        INSERT INTO message_recipients (scope_id, message_id)
        SELECT m.scope_id, m.id FROM messages m
         WHERE m.scope_id = s AND m.to_kind = 'task' AND m.from_agent_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM tasks t
                        WHERE t.scope_id = m.scope_id AND t.id = m.task_id
                          AND t.created_by_agent_id IS NULL)
           AND NOT EXISTS (SELECT 1 FROM message_recipients r
                            WHERE r.scope_id = m.scope_id AND r.message_id = m.id
                              AND r.recipient_agent_id IS NULL
                              AND r.recipient_session_id IS NULL)
        ON CONFLICT ON CONSTRAINT message_recipients_unique DO NOTHING;
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;

CREATE INDEX message_recipients_human_open ON message_recipients (scope_id, message_id)
 WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL AND acked_at IS NULL;
