-- axl:rebuild widens the `tasks.status` CHECK with `backlog`; the SQLite file of this name rebuilds `tasks`, so both carry the marker and an older axl refuses the database.
-- The task backlog (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md), Postgres
-- flavour. Kept in step with migrations/sqlite/202612200510_rebuild_tasks_backlog.sql. On
-- Postgres the CHECK is replaced in place, as 0012_delivery did.

ALTER TABLE tasks DROP CONSTRAINT tasks_status_check;
ALTER TABLE tasks ADD CONSTRAINT tasks_status_check
    CHECK (status IN ('requested', 'backlog', 'open', 'planning', 'claimed', 'blocked',
                      'review', 'delivering', 'done', 'cancelled'));
