-- The per-task key of task_events with the scope in front, so a join on
-- `(scope_id, task_id)` finds it. Postgres has statistics and already plans these joins
-- well; the index keeps the two schemas alike. Kept in step with
-- migrations/sqlite/202612130431_task_events_scope_task_index.sql.
SET LOCAL lock_timeout = '5s';
CREATE INDEX task_events_scope_task ON task_events (scope_id, task_id, created_at);
