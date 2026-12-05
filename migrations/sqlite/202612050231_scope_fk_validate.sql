-- Composite scope foreign keys (docs/superpowers/plans/2026-11-30-scoped-storage.md, Task 5)
-- are PostgreSQL only; see migrations/postgres/202612050231_scope_fk_validate.sql. A SQLite database holds one scope,
-- so a reference to another scope's row cannot exist there, and this version changes
-- nothing. It exists so both directories hold the same versions.
SELECT 1;
