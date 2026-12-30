-- `/ui/metrics`' guardrail rules read the period's `checked` events; without this index
-- the query walks every task event of the scope in the window. Kept in step with
-- migrations/sqlite/202612302138_task_events_checked_index.sql.
SET LOCAL lock_timeout = '5s';
CREATE INDEX task_events_checked ON task_events (scope_id, created_at) WHERE kind = 'checked';
