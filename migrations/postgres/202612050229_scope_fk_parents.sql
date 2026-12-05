-- Composite scope foreign keys, step 1 of 3: the parent keys
-- (docs/superpowers/plans/2026-11-30-scoped-storage.md, Task 5). Kept in step with
-- migrations/sqlite/202612050229_scope_fk_parents.sql (a no-op there).
--
-- Foreign-key checks ignore row-level security, so a single-column reference such as
-- `tasks.waiting_task_id -> tasks (id)` accepts another scope's id. Step 2 makes every
-- reference to a scoped table `(scope_id, col) -> parent (scope_id, id)`; a foreign key needs
-- a unique index on the referenced columns, so this step adds one to each of the 8 parents.
-- The `id` primary keys stay: lookups by id and the archive merge rely on them.
--
-- Built plainly inside the migration's transaction (a SHARE lock per parent: reads go on,
-- writes wait), as the server migrates before it serves. A contended lock fails with 55P03
-- after `lock_timeout` and the server retries at its next start.

SET LOCAL lock_timeout = '5s';

CREATE UNIQUE INDEX tasks_scope_id_key ON tasks (scope_id, id);
CREATE UNIQUE INDEX projects_scope_id_key ON projects (scope_id, id);
CREATE UNIQUE INDEX sessions_scope_id_key ON sessions (scope_id, id);
CREATE UNIQUE INDEX agents_scope_id_key ON agents (scope_id, id);
CREATE UNIQUE INDEX messages_scope_id_key ON messages (scope_id, id);
CREATE UNIQUE INDEX runners_scope_id_key ON runners (scope_id, id);
CREATE UNIQUE INDEX usage_records_scope_id_key ON usage_records (scope_id, id);
CREATE UNIQUE INDEX task_prs_scope_key ON task_prs (scope_id, task_id, url);
