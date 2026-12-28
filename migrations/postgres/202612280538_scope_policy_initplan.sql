-- The `axl_scope` policies' USING as an initplan: `scope_id = (SELECT axl_current_scope())`.
-- As `scope_id = axl_current_scope()` the plpgsql function ran once for every row a filter
-- checked; wrapped in a scalar subquery Postgres runs it once per statement
-- (tests/bench_ui.rs, `scope_filter`: an agent's `unread_count` went from 477 ms to 100 ms).
-- An unset scope still raises 42501, on the first row a statement reaches; a read, update or
-- delete that reaches no row now returns nothing instead of raising. WITH CHECK is
-- unchanged: every written row still runs the function.
--
-- ALTER POLICY takes an ACCESS EXCLUSIVE lock on each table for a catalog change only (no
-- rewrite, no scan). Under the lock timeout a busy table fails the migration, which rolls
-- back and runs again on the next start. Idempotent: it rewrites every `axl_scope` policy
-- of this schema to the same text.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    t text;
BEGIN
    FOR t IN
        SELECT c.relname
          FROM pg_policy p
          JOIN pg_class c ON c.oid = p.polrelid
         WHERE p.polname = 'axl_scope' AND c.relnamespace = current_schema()::regnamespace
         ORDER BY c.relname
    LOOP
        EXECUTE format(
            'ALTER POLICY axl_scope ON %I USING (scope_id = (SELECT axl_current_scope()))', t);
    END LOOP;
END $$;
