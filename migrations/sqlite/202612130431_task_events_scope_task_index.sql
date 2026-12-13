-- The per-task key of task_events with the scope in front, so a join on
-- `(scope_id, task_id)` (the process metrics' claim activity, a task's history) finds it.
-- Without planner statistics SQLite otherwise picks `task_events_scope_created_id` for such
-- a join (its `scope_id` matches one column, as `task_id` does in `task_events_task`) and
-- reads every event of the scope for each task: quadratic. Kept in step with
-- migrations/postgres/202612130431_task_events_scope_task_index.sql.
CREATE INDEX task_events_scope_task ON task_events (scope_id, task_id, created_at);
