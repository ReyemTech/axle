-- Taskless inbox wakes are queued when every agent session is busy or cannot be steered.
-- Keep at most one taskless wake per session and one wake per task as before.
ALTER TABLE pending_wakes DROP CONSTRAINT pending_wakes_pkey;
ALTER TABLE pending_wakes ALTER COLUMN task_id DROP NOT NULL;

CREATE UNIQUE INDEX pending_wakes_session_task
    ON pending_wakes (session_id, task_id) WHERE task_id IS NOT NULL;
CREATE UNIQUE INDEX pending_wakes_session_inbox
    ON pending_wakes (session_id) WHERE task_id IS NULL;
