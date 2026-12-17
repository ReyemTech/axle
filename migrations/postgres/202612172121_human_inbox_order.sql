-- Kept in step with migrations/sqlite/202612172121_human_inbox_order.sql.
--
-- The human's open rows in inbox order: `inbox(Human)` walks them by `inbox_seq` and stops at
-- its limit, and finds the rows still without a sequence, instead of reading and sorting
-- every unread row (~30,000 on a busy server) on each Activity › For you page. Plain
-- `CREATE INDEX` (a SHARE lock while it builds), before the server serves; `lock_timeout`
-- turns a wait behind a long writer into an error instead of a queue.

SET LOCAL lock_timeout = '5s';

CREATE INDEX message_recipients_human_open_seq ON message_recipients (scope_id, inbox_seq)
 WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL AND acked_at IS NULL;
