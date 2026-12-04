-- Every data row belongs to one scope (docs/superpowers/specs/2026-11-29-scoped-storage-design.md
-- §3.2–3.4, plan Task 3), PostgreSQL flavour. Kept in step with
-- migrations/sqlite/202612041835_scope_columns.sql.
--
-- 1. Each of the 44 scoped tables gains `scope_id uuid NOT NULL`. Adding it with the default
--    scope's id as a constant default is metadata-only on PG 11+ (no rewrite: existing rows
--    read the constant), and switching the default to `axl_current_scope()` afterwards is
--    catalogue-only, so later inserts take the transaction's scope or fail with 42501.
--    `tokens` stays server-level (no `scope_id`): `token_grants` says where a token may act.
-- 2. Unique keys made only of natural values lead with `scope_id`, so two scopes can hold the
--    same project key, PR, setting or cache entry. Keys that contain a scoped row's UUID are
--    already scope-safe; `host_aliases` is keyed by a server-level token, so it leads with
--    `scope_id` too.
-- 3. Indexes that serve whole-table scans lead with `scope_id`.
--
-- The table list is a literal, not read from the catalogue, so a table added later is not
-- silently included. Every statement takes its lock under `lock_timeout`: a start that meets a
-- long transaction fails and retries instead of queueing traffic behind it. Indexes are built
-- plainly (not CONCURRENTLY): sqlx runs this file in one transaction, and the server migrates
-- before it serves.
--
-- From here on, a migration that writes rows into a scoped table must set `axl.scope_id` per
-- scope (see AGENTS.md, "Migration versions").

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    default_scope uuid := (SELECT id FROM scopes WHERE name = 'default');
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
        EXECUTE format('ALTER TABLE %I ADD COLUMN scope_id uuid NOT NULL DEFAULT %L',
                       t, default_scope);
        EXECUTE format('ALTER TABLE %I ALTER COLUMN scope_id SET DEFAULT axl_current_scope()', t);
    END LOOP;
END $$;

-- Natural keys, per scope.
ALTER TABLE projects DROP CONSTRAINT projects_key_key;
ALTER TABLE projects ADD CONSTRAINT projects_key_key UNIQUE (scope_id, key);

DROP INDEX projects_local_folder;
CREATE UNIQUE INDEX projects_local_folder ON projects (scope_id, local_host, local_folder)
    WHERE local_folder IS NOT NULL;

-- `project_id` is nullable, so `(NULL, host, harness)` is a natural key too: same name, so
-- `ON CONFLICT ON CONSTRAINT agents_identity` keeps working.
ALTER TABLE agents DROP CONSTRAINT agents_identity;
ALTER TABLE agents ADD CONSTRAINT agents_identity
    UNIQUE NULLS NOT DISTINCT (scope_id, project_id, host, harness);

DROP INDEX task_prs_repo_number;
CREATE UNIQUE INDEX task_prs_repo_number ON task_prs (scope_id, repo, number);
DROP INDEX task_prs_url;
CREATE UNIQUE INDEX task_prs_url ON task_prs (scope_id, url);

DROP INDEX usage_dedupe;
CREATE UNIQUE INDEX usage_dedupe ON usage_records (scope_id, harness, dedupe_key);

ALTER TABLE settings DROP CONSTRAINT settings_pkey;
ALTER TABLE settings ADD PRIMARY KEY (scope_id, scope, key);

ALTER TABLE github_cache DROP CONSTRAINT github_cache_pkey;
ALTER TABLE github_cache ADD PRIMARY KEY (scope_id, key);

ALTER TABLE github_health DROP CONSTRAINT github_health_pkey;
ALTER TABLE github_health ADD PRIMARY KEY (scope_id, scope);

-- One row per scope; the CHECK on `id` stays, so the upsert keeps naming it.
ALTER TABLE server_settings DROP CONSTRAINT server_settings_pkey;
ALTER TABLE server_settings ADD PRIMARY KEY (scope_id, id);

ALTER TABLE account_limits DROP CONSTRAINT account_limits_pkey;
ALTER TABLE account_limits ADD PRIMARY KEY (scope_id, host, harness, account_ref, window_minutes);

ALTER TABLE untracked_prs DROP CONSTRAINT untracked_prs_pkey;
ALTER TABLE untracked_prs ADD PRIMARY KEY (scope_id, repo, number);

ALTER TABLE needs_you_hides DROP CONSTRAINT needs_you_hides_pkey;
ALTER TABLE needs_you_hides ADD PRIMARY KEY (scope_id, card_key);

ALTER TABLE host_aliases DROP CONSTRAINT host_aliases_pkey;
ALTER TABLE host_aliases ADD PRIMARY KEY (scope_id, token_id, host);

-- Whole-table scans, per scope.
DROP INDEX enrollments_status_expiry;
CREATE INDEX enrollments_status_expiry ON enrollments (scope_id, status, expires_at);
DROP INDEX usage_time;
CREATE INDEX usage_time ON usage_records (scope_id, occurred_at);
DROP INDEX outbox_unpublished;
CREATE INDEX outbox_unpublished ON outbox (scope_id, published_at, seq);
DROP INDEX tasks_done;
CREATE INDEX tasks_done ON tasks (scope_id, done_at, id) WHERE status = 'done';
DROP INDEX tasks_request_dedupe;
CREATE INDEX tasks_request_dedupe ON tasks (scope_id, request_dedupe_key, created_at);
DROP INDEX setting_events_scope;
CREATE INDEX setting_events_scope ON setting_events (scope_id, scope, seq);
DROP INDEX project_aliases_key;
CREATE INDEX project_aliases_key ON project_aliases (scope_id, key, created_at);
DROP INDEX project_aliases_folder;
CREATE INDEX project_aliases_folder
    ON project_aliases (scope_id, local_host, local_folder, created_at);
DROP INDEX host_releases_host;
CREATE INDEX host_releases_host ON host_releases (scope_id, host);
CREATE INDEX projects_scope ON projects (scope_id, created_at);
CREATE INDEX delegations_open ON delegations (scope_id, status);
