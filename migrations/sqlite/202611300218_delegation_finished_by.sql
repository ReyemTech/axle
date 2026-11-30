-- Delegations: what closed a delegation, SQLite flavour. Kept in step with
-- migrations/postgres/202611300218_delegation_finished_by.sql.
--
-- Why a `done` delegation closed: `subagent` (its SubagentStop, its SubagentHandback, or a
-- foreground launch that reported it completed) or `task` (the linked task became done or
-- cancelled). A launch report that corrects a guessed subagent id moves only a done state
-- the subagent caused; one its task caused stays with that task. NULL on rows closed before
-- this column existed (read as `subagent`) and on open rows.
ALTER TABLE delegations ADD COLUMN finished_by TEXT
    CHECK (finished_by IN ('subagent', 'task'));
