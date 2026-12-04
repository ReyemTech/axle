-- Forced row-level security on every scoped table
-- (docs/superpowers/specs/2026-11-29-scoped-storage-design.md §3.5, plan Task 4). Kept in
-- step with migrations/sqlite/202612042025_scope_rls.sql (a no-op there).
--
-- Each of the 44 tables that carry `scope_id` gets one policy, `axl_scope`, whose USING and
-- WITH CHECK both compare `scope_id` with `axl_current_scope()`: a statement sees and writes
-- only the rows of the scope its transaction bound with `set_config('axl.scope_id', …, true)`,
-- and with none bound, every SELECT, INSERT, UPDATE and DELETE on these tables raises 42501.
-- FORCE makes the table owner subject too, so a single-role deployment is filtered as well.
-- Superusers and BYPASSRLS roles are never filtered: `Storage::isolation` reports them and the
-- server then serves one scope at most.
--
-- No policy, and no row-level security, on the unscoped tables: `scopes`, `scope_keys`
-- (resolves a token, enrollment or hook key to its scope before any scope is bound),
-- `token_grants`, `tokens` and `_sqlx_migrations`.
--
-- Grants to a separate runtime role are not here (role names differ per deployment): the
-- server issues them after migrating when AXL_MIGRATE_DATABASE_URL is set.
--
-- The list is the literal of 202612041835_scope_columns.sql, so a table added later is not
-- silently included: a new scoped table enables, forces and adds the policy in its own
-- migration (tests/pg_rls.rs, `catalogue_rls_forced`, fails otherwise).

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY[
        'projects', 'project_aliases',
        'enrollments', 'host_aliases', 'host_releases',
        'agents', 'sessions', 'session_tools', 'session_runtime', 'agent_cursors',
        'tasks', 'task_projects', 'task_events', 'task_links', 'task_workspaces',
        'file_reservations', 'delegations',
        'session_handoffs',
        'messages', 'message_recipients', 'outbox',
        'usage_records', 'usage_allocations', 'account_limits', 'session_limit_accounts',
        'settings', 'setting_events', 'server_settings',
        'project_wake_settings', 'runners', 'wake_attempts', 'pending_wakes',
        'project_delivery', 'task_stages', 'delivery_signals', 'delivery_versions',
        'delivery_hooks',
        'task_prs', 'pending_pr_merges', 'untracked_prs', 'review_findings', 'github_cache',
        'github_health',
        'needs_you_hides'
    ] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY axl_scope ON %I
                 USING (scope_id = axl_current_scope())
                 WITH CHECK (scope_id = axl_current_scope())', t);
    END LOOP;
END $$;
