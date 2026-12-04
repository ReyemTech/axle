-- Row-level security (docs/superpowers/specs/2026-11-29-scoped-storage-design.md §3.5) is
-- PostgreSQL only; see migrations/postgres/202612042025_scope_rls.sql. SQLite holds one scope
-- and filters every statement on `scope_id` itself, so this version changes nothing here. It
-- exists so both directories hold the same versions.
SELECT 1;
