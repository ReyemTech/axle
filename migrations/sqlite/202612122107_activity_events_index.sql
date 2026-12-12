-- The cross-project Activity feed scans the current scope newest first.
CREATE INDEX task_events_scope_created_id ON task_events (scope_id, created_at, id);
