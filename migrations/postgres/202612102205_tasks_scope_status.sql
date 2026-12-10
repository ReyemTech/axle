-- Kept in step with migrations/sqlite/202612102205_tasks_scope_status.sql.
--
-- Every page's top bar, the board columns and the Needs you cards list tasks by status
-- across all projects (`list_tasks` with a status and no project). `tasks_project_status`
-- leads with the project, so those reads scanned every task in the scope, done ones
-- included, and grew with the table.

SET LOCAL lock_timeout = '5s';

CREATE INDEX tasks_scope_status ON tasks (scope_id, status, created_at);
