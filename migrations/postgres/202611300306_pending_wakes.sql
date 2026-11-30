-- Deferred wakes, Postgres flavour. Kept in step with
-- migrations/sqlite/202611300306_pending_wakes.sql.
--
-- A wake for a task's holder that arrived while its session was busy (mid-turn, settling or
-- already reserved). One row per session and task; a later trigger replaces the row's
-- trigger, sender and time. When the session goes idle the wake service sends one wake
-- naming every pending task, then deletes the rows it sent. `from_agent_id` is the peer
-- whose post caused a `peer_post` wake, so the sent wake counts against the peer budgets.
-- `wake_attempts.outcome` is unchecked text, so its new `deferred` value needs no change.
CREATE TABLE pending_wakes (
    session_id     uuid NOT NULL REFERENCES sessions(id),
    task_id        uuid NOT NULL REFERENCES tasks(id),
    trigger        text NOT NULL,
    from_agent_id  uuid REFERENCES agents(id),
    at             timestamptz NOT NULL,
    PRIMARY KEY (session_id, task_id)
);
CREATE INDEX pending_wakes_task ON pending_wakes (task_id);
