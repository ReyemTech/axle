-- Taskless inbox wakes are queued when every agent session is busy or cannot be steered.
-- Keep at most one taskless wake per session and one wake per task as before.
CREATE TABLE pending_wakes_new (
    session_id     TEXT NOT NULL REFERENCES sessions(id),
    task_id        TEXT REFERENCES tasks(id),
    trigger        TEXT NOT NULL,
    from_agent_id  TEXT REFERENCES agents(id),
    at             TEXT NOT NULL
);

INSERT INTO pending_wakes_new (session_id, task_id, trigger, from_agent_id, at)
SELECT session_id, task_id, trigger, from_agent_id, at FROM pending_wakes;

DROP TABLE pending_wakes;
ALTER TABLE pending_wakes_new RENAME TO pending_wakes;

CREATE UNIQUE INDEX pending_wakes_session_task
    ON pending_wakes (session_id, task_id) WHERE task_id IS NOT NULL;
CREATE UNIQUE INDEX pending_wakes_session_inbox
    ON pending_wakes (session_id) WHERE task_id IS NULL;
CREATE INDEX pending_wakes_task ON pending_wakes (task_id);
