-- The task backlog's columns (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202612200511_task_backlog_columns.sql.
--
-- `plan_only`: the human pressed Plan this on a backlog task; a claim plans it and never
-- builds it, and the approved plan returns it to the backlog. `docs`: the names of the
-- project docs the task comes from, a JSON array.
ALTER TABLE tasks ADD COLUMN plan_only INTEGER NOT NULL DEFAULT 0 CHECK (plan_only IN (0, 1));
ALTER TABLE tasks ADD COLUMN docs TEXT NOT NULL DEFAULT '[]';
