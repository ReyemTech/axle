-- Indexes that make purging one scope cheap (`Storage::purge_scope`).
--
-- A purge deletes a disabled scope's rows in batches, children before parents:
-- `DELETE FROM t WHERE ctid IN (SELECT ctid FROM t WHERE scope_id = $1 LIMIT n)`. These 22
-- scoped tables have no index leading with `scope_id`, so each batch would scan the whole
-- shared table; with one, it is an index range. And because children go first, each parent
-- row's foreign-key lookup (`scope_id = $1 AND col = $2`) hits an empty range of the child's
-- `scope_id` index instead of scanning a child column that has no index of its own.
--
-- `tasks.origin_task_id` is the one unindexed self-reference on a large table: a purge nulls
-- it first, so the lookup each task delete makes is an empty partial index.
--
-- Plain `CREATE INDEX` (a SHARE lock while it builds), before the server serves, as the
-- scope-column migration does; `lock_timeout` turns a wait behind a long writer into an error
-- instead of a queue.

SET LOCAL lock_timeout = '5s';

CREATE INDEX agent_cursors_scope_id ON agent_cursors (scope_id);
CREATE INDEX delivery_hooks_scope_id ON delivery_hooks (scope_id);
CREATE INDEX delivery_signals_scope_id ON delivery_signals (scope_id);
CREATE INDEX delivery_versions_scope_id ON delivery_versions (scope_id);
CREATE INDEX file_reservations_scope_id ON file_reservations (scope_id);
CREATE INDEX message_recipients_scope_id ON message_recipients (scope_id);
CREATE INDEX pending_pr_merges_scope_id ON pending_pr_merges (scope_id);
CREATE INDEX pending_wakes_scope_id ON pending_wakes (scope_id);
CREATE INDEX project_delivery_scope_id ON project_delivery (scope_id);
CREATE INDEX project_wake_settings_scope_id ON project_wake_settings (scope_id);
CREATE INDEX review_findings_scope_id ON review_findings (scope_id);
CREATE INDEX session_handoffs_scope_id ON session_handoffs (scope_id);
CREATE INDEX session_limit_accounts_scope_id ON session_limit_accounts (scope_id);
CREATE INDEX session_runtime_scope_id ON session_runtime (scope_id);
CREATE INDEX session_tools_scope_id ON session_tools (scope_id);
CREATE INDEX task_events_scope_id ON task_events (scope_id);
CREATE INDEX task_links_scope_id ON task_links (scope_id);
CREATE INDEX task_projects_scope_id ON task_projects (scope_id);
CREATE INDEX task_stages_scope_id ON task_stages (scope_id);
CREATE INDEX task_workspaces_scope_id ON task_workspaces (scope_id);
CREATE INDEX usage_allocations_scope_id ON usage_allocations (scope_id);
CREATE INDEX wake_attempts_scope_id ON wake_attempts (scope_id);

CREATE INDEX tasks_origin_task ON tasks (origin_task_id) WHERE origin_task_id IS NOT NULL;
