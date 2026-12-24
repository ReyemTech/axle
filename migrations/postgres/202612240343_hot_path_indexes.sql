-- Hot-path probes that production EXPLAIN showed reading far more than they return:
-- `delivery_in_flight` looks up each row's sends by task (only `engine_sends_pr` existed),
-- the rule probes match `engine_marks` on `lower(repo_path)` and `number` (the unique key
-- is on the raw path), and `insert_usage`'s `held_tasks` filters `task_events` by
-- `actor_session_id`, which scanned the whole table. Kept in step with
-- migrations/sqlite/202612240343_hot_path_indexes.sql.
SET LOCAL lock_timeout = '5s';
CREATE INDEX engine_sends_task ON engine_sends (scope_id, task_id);
CREATE INDEX engine_marks_repo_number ON engine_marks (scope_id, lower(repo_path), number);
CREATE INDEX task_events_scope_actor_session ON task_events (scope_id, actor_session_id, created_at);
