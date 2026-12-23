-- axl:rebuild widens the `tokens.kind` and `enrollments.purpose` CHECKs with `operator`; the SQLite file of this name rebuilds both tables, so both carry the marker and an older axl refuses the database.
-- Operator tokens (docs/superpowers/specs/2026-12-23-public-operator-api-design.md), Postgres
-- flavour. Kept in step with migrations/sqlite/202612232350_rebuild_token_kinds.sql. On
-- Postgres the CHECKs are replaced in place, as 202612200510_rebuild_tasks_backlog did.
SET LOCAL lock_timeout = '5s';

ALTER TABLE tokens DROP CONSTRAINT tokens_kind_check;
ALTER TABLE tokens ADD CONSTRAINT tokens_kind_check
    CHECK (kind IN ('agent', 'node', 'run', 'operator'));
ALTER TABLE enrollments DROP CONSTRAINT enrollments_purpose_check;
ALTER TABLE enrollments ADD CONSTRAINT enrollments_purpose_check
    CHECK (purpose IN ('agent', 'node', 'operator'));
