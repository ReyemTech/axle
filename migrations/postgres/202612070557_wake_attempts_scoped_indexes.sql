-- Wake caps count `wake_attempts` rows of one session (or one task) since a time, many times
-- per routed call. Every such read is filtered by the scope (the row-level security policy,
-- and the store's own `scope_id = axl_current_scope()`), so the indexes lead with `scope_id`
-- and end with `created_at`: the count is one index range. They replace the older
-- `(session_id, created_at)` and `(task_id, created_at)` indexes; the scoped foreign keys'
-- `(scope_id, session_id)` and `(scope_id, task_id)` lookups use the new ones too.
--
-- Plain `CREATE INDEX` (a SHARE lock while it builds), before the server serves, as the
-- scope purge indexes do; `lock_timeout` turns a wait behind a long writer into an error
-- instead of a queue.

SET LOCAL lock_timeout = '5s';

CREATE INDEX wake_attempts_scope_session ON wake_attempts (scope_id, session_id, created_at);
CREATE INDEX wake_attempts_scope_task ON wake_attempts (scope_id, task_id, created_at);
-- The retention sweep deletes a scope's rows older than a cutoff, in batches: an index
-- range of the oldest rows, not a scan of the whole log per batch.
CREATE INDEX wake_attempts_scope_created ON wake_attempts (scope_id, created_at);
DROP INDEX wake_attempts_session;
DROP INDEX wake_attempts_task;
