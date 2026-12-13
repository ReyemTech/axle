-- Each task's events of one kind, newest or oldest first: what Needs you reads on every
-- render (`latest_task_events` for review and conflict starts, `task_events_of_kind` for the
-- PR overlap episodes) and a task page's conflict episode (`task_events_page` with a kind).
-- `task_events_task` reaches a task's whole history and filters the kind row by row; a task
-- that has run for days holds thousands of lease renewals, so that read grew with every
-- renewal. Kept in step with migrations/sqlite/202612131550_task_events_task_kind_index.sql.
SET LOCAL lock_timeout = '5s';
CREATE INDEX task_events_scope_task_kind ON task_events (scope_id, task_id, kind, created_at, id);
