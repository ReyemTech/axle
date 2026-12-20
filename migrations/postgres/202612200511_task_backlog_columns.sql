-- The task backlog's columns (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202612200511_task_backlog_columns.sql.
--
-- `plan_only`: the human pressed Plan this on a backlog task; a claim plans it and never
-- builds it, and the approved plan returns it to the backlog. `docs`: the names of the
-- project docs the task comes from, a JSON array.
ALTER TABLE tasks ADD COLUMN plan_only boolean NOT NULL DEFAULT false;
ALTER TABLE tasks ADD COLUMN docs jsonb NOT NULL DEFAULT '[]'::jsonb;
