-- Row-level security is PostgreSQL only; see
-- migrations/postgres/202612280538_scope_policy_initplan.sql. SQLite filters every statement
-- on `scope_id` itself, so this version changes nothing here. It exists so both directories
-- hold the same versions.
SELECT 1;
