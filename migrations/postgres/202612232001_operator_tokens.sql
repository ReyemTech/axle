-- Operator tokens (docs/superpowers/specs/2026-12-23-public-operator-api-design.md), Postgres
-- flavour; kept in step with the other backend's file of this name.
--
-- An operator token's role (`owner`, `device` or `teammate`), and the role a device-flow
-- approval chose for the token its enrollment mints. Plain text without CHECK, so later
-- roles need no rebuild; NULL for every other kind. Additive only: two nullable columns,
-- no rows written.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tokens ADD COLUMN role TEXT;
ALTER TABLE enrollments ADD COLUMN role TEXT;
