-- no-transaction
-- Every data row belongs to one scope (docs/superpowers/specs/2026-11-29-scoped-storage-design.md
-- §3.2–3.4, §4, plan Task 3), SQLite flavour. Kept in step with
-- migrations/postgres/202612041835_scope_columns.sql.
--
-- A SQLite database holds one scope; the column exists so every statement can filter on it and
-- an archive keeps its rows' scope between backends. `tokens` stays server-level.
--
-- - Nine tables whose key leads with `scope_id` now are rebuilt (SQLite cannot change a key in
--   place), with the create-copy-drop-rename procedure of 0002/0010: `projects` (UNIQUE key),
--   `settings`, `github_cache`, `github_health`, `server_settings`, `account_limits`,
--   `untracked_prs`, `needs_you_hides` and `host_aliases` (primary keys). Every column, CHECK,
--   REFERENCES and ON DELETE of today's definition is kept. Other tables' references name the
--   table, so they bind to the rebuilt one.
-- - The other 35 get `ADD COLUMN scope_id TEXT NOT NULL DEFAULT ''`, backfilled with the
--   default scope inside the same transaction (one transaction keeps the full-row updates of
--   the large tables fast). `messages_fts_update` fires only on `UPDATE OF subject, body`, so
--   the backfill does not reindex.
-- - Each of the 44 tables gets two triggers: an insert that leaves `scope_id` empty aborts (so
--   a statement that forgets to bind the scope fails), and `scope_id` never changes.
-- - Unique keys made only of natural values, and the indexes of whole-table scans, lead with
--   `scope_id`.
--
-- Foreign keys must be off while a table is dropped, and `PRAGMA foreign_keys` is a no-op
-- inside a transaction, so this runs outside sqlx's transaction and opens its own.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

-- projects: UNIQUE (scope_id, key).
CREATE TABLE projects_new (
    id            TEXT PRIMARY KEY,
    key           TEXT NOT NULL,
    display_name  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    local_host    TEXT,
    local_folder  TEXT,
    adopt_key     TEXT,
    merged_into   TEXT REFERENCES projects(id),
    scope_id TEXT NOT NULL DEFAULT '',
    UNIQUE (scope_id, key)
);
INSERT INTO projects_new (scope_id, id, key, display_name, created_at, local_host, local_folder,
                          adopt_key, merged_into)
SELECT (SELECT id FROM scopes), id, key, display_name, created_at, local_host, local_folder,
       adopt_key, merged_into
  FROM projects;
DROP TABLE projects;
ALTER TABLE projects_new RENAME TO projects;
CREATE UNIQUE INDEX projects_local_folder ON projects (scope_id, local_host, local_folder)
    WHERE local_folder IS NOT NULL;
CREATE INDEX projects_scope ON projects (scope_id, created_at);

-- settings: PRIMARY KEY (scope_id, scope, key).
CREATE TABLE settings_new (
    scope      TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL CHECK (json_valid(value)),
    updated_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, scope, key)
);
INSERT INTO settings_new (scope_id, scope, key, value, updated_at, updated_by)
SELECT (SELECT id FROM scopes), scope, key, value, updated_at, updated_by FROM settings;
DROP TABLE settings;
ALTER TABLE settings_new RENAME TO settings;

-- github_cache: PRIMARY KEY (scope_id, key).
CREATE TABLE github_cache_new (
    key        TEXT NOT NULL,                           -- method + path + query
    etag       TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, key)
);
INSERT INTO github_cache_new (scope_id, key, etag, fetched_at)
SELECT (SELECT id FROM scopes), key, etag, fetched_at FROM github_cache;
DROP TABLE github_cache;
ALTER TABLE github_cache_new RENAME TO github_cache;

-- github_health: PRIMARY KEY (scope_id, scope).
CREATE TABLE github_health_new (
    scope      TEXT NOT NULL,                           -- `token` or a project id
    state      TEXT NOT NULL
               CHECK (state IN ('ok', 'missing', 'rejected', 'rate_limited', 'no_access',
                                'unreachable')),
    since      TEXT NOT NULL,
    until      TEXT,
    last_ok_at TEXT,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, scope)
);
INSERT INTO github_health_new (scope_id, scope, state, since, until, last_ok_at)
SELECT (SELECT id FROM scopes), scope, state, since, until, last_ok_at FROM github_health;
DROP TABLE github_health;
ALTER TABLE github_health_new RENAME TO github_health;

-- server_settings: one row per scope, PRIMARY KEY (scope_id, id); the CHECK on `id` stays.
CREATE TABLE server_settings_new (
    id               INTEGER NOT NULL CHECK (id = 1),
    wake_paused      INTEGER NOT NULL DEFAULT 0 CHECK (wake_paused IN (0, 1)),
    headless_paused  INTEGER NOT NULL DEFAULT 0 CHECK (headless_paused IN (0, 1)),
    updated_at       TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, id)
);
INSERT INTO server_settings_new (scope_id, id, wake_paused, headless_paused, updated_at)
SELECT (SELECT id FROM scopes), id, wake_paused, headless_paused, updated_at FROM server_settings;
DROP TABLE server_settings;
ALTER TABLE server_settings_new RENAME TO server_settings;

-- account_limits: PRIMARY KEY (scope_id, host, harness, account_ref, window_minutes).
CREATE TABLE account_limits_new (
    host           TEXT NOT NULL,
    harness        TEXT NOT NULL,
    account_ref    TEXT NOT NULL,
    window_minutes INTEGER NOT NULL CHECK (window_minutes > 0),
    used_percent   REAL NOT NULL CHECK (used_percent >= 0 AND used_percent <= 100),
    resets_at      TEXT,
    plan           TEXT,
    source         TEXT NOT NULL CHECK (source IN
                       ('codex_app_server', 'codex_rollout', 'claude_statusline', 'claude_sdk')),
    session_id     TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    observed_at    TEXT NOT NULL,
    received_at    TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, host, harness, account_ref, window_minutes)
);
INSERT INTO account_limits_new (scope_id, host, harness, account_ref, window_minutes, used_percent,
                                resets_at, plan, source, session_id, observed_at, received_at)
SELECT (SELECT id FROM scopes), host, harness, account_ref, window_minutes, used_percent,
       resets_at, plan, source, session_id, observed_at, received_at
  FROM account_limits;
DROP TABLE account_limits;
ALTER TABLE account_limits_new RENAME TO account_limits;
CREATE INDEX account_limits_session ON account_limits (session_id, observed_at);

-- untracked_prs: PRIMARY KEY (scope_id, repo, number).
CREATE TABLE untracked_prs_new (
    project_id    TEXT NOT NULL REFERENCES projects(id),
    repo          TEXT NOT NULL,
    number        INTEGER NOT NULL,
    url           TEXT NOT NULL,
    title         TEXT NOT NULL,
    author        TEXT NOT NULL,
    is_bot        INTEGER NOT NULL DEFAULT 0 CHECK (is_bot IN (0, 1)),
    head_ref      TEXT NOT NULL,
    base_ref      TEXT NOT NULL,
    head_sha      TEXT NOT NULL,
    trouble       TEXT NOT NULL DEFAULT '[]',   -- JSON: "ci_failing", "conflict", "findings"
    first_seen_at TEXT NOT NULL,
    last_seen_at  TEXT NOT NULL,
    dismissed_at  TEXT,                         -- hidden by the human, until the head moves
    adopted_task  TEXT REFERENCES tasks(id),    -- set when a task was created for it
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, repo, number)
);
INSERT INTO untracked_prs_new (scope_id, project_id, repo, number, url, title, author, is_bot,
                               head_ref, base_ref, head_sha, trouble, first_seen_at,
                               last_seen_at, dismissed_at, adopted_task)
SELECT (SELECT id FROM scopes), project_id, repo, number, url, title, author, is_bot, head_ref,
       base_ref, head_sha, trouble, first_seen_at, last_seen_at, dismissed_at, adopted_task
  FROM untracked_prs;
DROP TABLE untracked_prs;
ALTER TABLE untracked_prs_new RENAME TO untracked_prs;
CREATE INDEX untracked_prs_project ON untracked_prs (project_id);

-- needs_you_hides: PRIMARY KEY (scope_id, card_key).
CREATE TABLE needs_you_hides_new (
    card_key    TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    until       TEXT,
    created_at  TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, card_key)
);
INSERT INTO needs_you_hides_new (scope_id, card_key, fingerprint, until, created_at)
SELECT (SELECT id FROM scopes), card_key, fingerprint, until, created_at FROM needs_you_hides;
DROP TABLE needs_you_hides;
ALTER TABLE needs_you_hides_new RENAME TO needs_you_hides;

-- host_aliases: keyed by a server-level token, so PRIMARY KEY (scope_id, token_id, host).
CREATE TABLE host_aliases_new (
    token_id    TEXT NOT NULL REFERENCES tokens(id),
    host        TEXT NOT NULL,
    to_host     TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, token_id, host)
);
INSERT INTO host_aliases_new (scope_id, token_id, host, to_host, created_at)
SELECT (SELECT id FROM scopes), token_id, host, to_host, created_at FROM host_aliases;
DROP TABLE host_aliases;
ALTER TABLE host_aliases_new RENAME TO host_aliases;

-- The other 35 tables: add, then backfill.
ALTER TABLE project_aliases ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE enrollments ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE host_releases ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE agents ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE sessions ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE session_tools ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE session_runtime ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE agent_cursors ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE tasks ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_projects ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_events ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_links ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_workspaces ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE file_reservations ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE delegations ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE session_handoffs ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE messages ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE message_recipients ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE outbox ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE usage_records ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE usage_allocations ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE session_limit_accounts ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE setting_events ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE project_wake_settings ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE runners ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE wake_attempts ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE pending_wakes ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE project_delivery ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_stages ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE delivery_signals ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE delivery_versions ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE delivery_hooks ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE task_prs ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE pending_pr_merges ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';
ALTER TABLE review_findings ADD COLUMN scope_id TEXT NOT NULL DEFAULT '';

UPDATE project_aliases SET scope_id = (SELECT id FROM scopes);
UPDATE enrollments SET scope_id = (SELECT id FROM scopes);
UPDATE host_releases SET scope_id = (SELECT id FROM scopes);
UPDATE agents SET scope_id = (SELECT id FROM scopes);
UPDATE sessions SET scope_id = (SELECT id FROM scopes);
UPDATE session_tools SET scope_id = (SELECT id FROM scopes);
UPDATE session_runtime SET scope_id = (SELECT id FROM scopes);
UPDATE agent_cursors SET scope_id = (SELECT id FROM scopes);
UPDATE tasks SET scope_id = (SELECT id FROM scopes);
UPDATE task_projects SET scope_id = (SELECT id FROM scopes);
UPDATE task_events SET scope_id = (SELECT id FROM scopes);
UPDATE task_links SET scope_id = (SELECT id FROM scopes);
UPDATE task_workspaces SET scope_id = (SELECT id FROM scopes);
UPDATE file_reservations SET scope_id = (SELECT id FROM scopes);
UPDATE delegations SET scope_id = (SELECT id FROM scopes);
UPDATE session_handoffs SET scope_id = (SELECT id FROM scopes);
UPDATE messages SET scope_id = (SELECT id FROM scopes);
UPDATE message_recipients SET scope_id = (SELECT id FROM scopes);
UPDATE outbox SET scope_id = (SELECT id FROM scopes);
UPDATE usage_records SET scope_id = (SELECT id FROM scopes);
UPDATE usage_allocations SET scope_id = (SELECT id FROM scopes);
UPDATE session_limit_accounts SET scope_id = (SELECT id FROM scopes);
UPDATE setting_events SET scope_id = (SELECT id FROM scopes);
UPDATE project_wake_settings SET scope_id = (SELECT id FROM scopes);
UPDATE runners SET scope_id = (SELECT id FROM scopes);
UPDATE wake_attempts SET scope_id = (SELECT id FROM scopes);
UPDATE pending_wakes SET scope_id = (SELECT id FROM scopes);
UPDATE project_delivery SET scope_id = (SELECT id FROM scopes);
UPDATE task_stages SET scope_id = (SELECT id FROM scopes);
UPDATE delivery_signals SET scope_id = (SELECT id FROM scopes);
UPDATE delivery_versions SET scope_id = (SELECT id FROM scopes);
UPDATE delivery_hooks SET scope_id = (SELECT id FROM scopes);
UPDATE task_prs SET scope_id = (SELECT id FROM scopes);
UPDATE pending_pr_merges SET scope_id = (SELECT id FROM scopes);
UPDATE review_findings SET scope_id = (SELECT id FROM scopes);

-- Natural keys, per scope.
DROP INDEX agents_identity;
CREATE UNIQUE INDEX agents_identity ON agents (scope_id, IFNULL(project_id, ''), host, harness);
DROP INDEX task_prs_repo_number;
CREATE UNIQUE INDEX task_prs_repo_number ON task_prs (scope_id, repo, number);
DROP INDEX task_prs_url;
CREATE UNIQUE INDEX task_prs_url ON task_prs (scope_id, url);
DROP INDEX usage_dedupe;
CREATE UNIQUE INDEX usage_dedupe ON usage_records (scope_id, harness, dedupe_key);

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
CREATE INDEX delegations_open ON delegations (scope_id, status);

-- Two triggers per scoped table: an insert must name its scope, and the scope never changes.
CREATE TRIGGER projects_scope_required BEFORE INSERT ON projects WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER projects_scope_fixed BEFORE UPDATE OF scope_id ON projects WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER project_aliases_scope_required BEFORE INSERT ON project_aliases WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_aliases_scope_fixed BEFORE UPDATE OF scope_id ON project_aliases WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER enrollments_scope_required BEFORE INSERT ON enrollments WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER enrollments_scope_fixed BEFORE UPDATE OF scope_id ON enrollments WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER host_aliases_scope_required BEFORE INSERT ON host_aliases WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER host_aliases_scope_fixed BEFORE UPDATE OF scope_id ON host_aliases WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER host_releases_scope_required BEFORE INSERT ON host_releases WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER host_releases_scope_fixed BEFORE UPDATE OF scope_id ON host_releases WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER agents_scope_required BEFORE INSERT ON agents WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER agents_scope_fixed BEFORE UPDATE OF scope_id ON agents WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER sessions_scope_required BEFORE INSERT ON sessions WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER sessions_scope_fixed BEFORE UPDATE OF scope_id ON sessions WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER session_tools_scope_required BEFORE INSERT ON session_tools WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER session_tools_scope_fixed BEFORE UPDATE OF scope_id ON session_tools WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER session_runtime_scope_required BEFORE INSERT ON session_runtime WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER session_runtime_scope_fixed BEFORE UPDATE OF scope_id ON session_runtime WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER agent_cursors_scope_required BEFORE INSERT ON agent_cursors WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER agent_cursors_scope_fixed BEFORE UPDATE OF scope_id ON agent_cursors WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER tasks_scope_required BEFORE INSERT ON tasks WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER tasks_scope_fixed BEFORE UPDATE OF scope_id ON tasks WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_projects_scope_required BEFORE INSERT ON task_projects WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_projects_scope_fixed BEFORE UPDATE OF scope_id ON task_projects WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_events_scope_required BEFORE INSERT ON task_events WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_events_scope_fixed BEFORE UPDATE OF scope_id ON task_events WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_links_scope_required BEFORE INSERT ON task_links WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_links_scope_fixed BEFORE UPDATE OF scope_id ON task_links WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_workspaces_scope_required BEFORE INSERT ON task_workspaces WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_workspaces_scope_fixed BEFORE UPDATE OF scope_id ON task_workspaces WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER file_reservations_scope_required BEFORE INSERT ON file_reservations WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER file_reservations_scope_fixed BEFORE UPDATE OF scope_id ON file_reservations WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER delegations_scope_required BEFORE INSERT ON delegations WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delegations_scope_fixed BEFORE UPDATE OF scope_id ON delegations WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER session_handoffs_scope_required BEFORE INSERT ON session_handoffs WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER session_handoffs_scope_fixed BEFORE UPDATE OF scope_id ON session_handoffs WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER messages_scope_required BEFORE INSERT ON messages WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER messages_scope_fixed BEFORE UPDATE OF scope_id ON messages WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER message_recipients_scope_required BEFORE INSERT ON message_recipients WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER message_recipients_scope_fixed BEFORE UPDATE OF scope_id ON message_recipients WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER outbox_scope_required BEFORE INSERT ON outbox WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER outbox_scope_fixed BEFORE UPDATE OF scope_id ON outbox WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER usage_records_scope_required BEFORE INSERT ON usage_records WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER usage_records_scope_fixed BEFORE UPDATE OF scope_id ON usage_records WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER usage_allocations_scope_required BEFORE INSERT ON usage_allocations WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER usage_allocations_scope_fixed BEFORE UPDATE OF scope_id ON usage_allocations WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER account_limits_scope_required BEFORE INSERT ON account_limits WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER account_limits_scope_fixed BEFORE UPDATE OF scope_id ON account_limits WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER session_limit_accounts_scope_required BEFORE INSERT ON session_limit_accounts WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER session_limit_accounts_scope_fixed BEFORE UPDATE OF scope_id ON session_limit_accounts WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER settings_scope_required BEFORE INSERT ON settings WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER settings_scope_fixed BEFORE UPDATE OF scope_id ON settings WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER setting_events_scope_required BEFORE INSERT ON setting_events WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER setting_events_scope_fixed BEFORE UPDATE OF scope_id ON setting_events WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER server_settings_scope_required BEFORE INSERT ON server_settings WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER server_settings_scope_fixed BEFORE UPDATE OF scope_id ON server_settings WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER project_wake_settings_scope_required BEFORE INSERT ON project_wake_settings WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_wake_settings_scope_fixed BEFORE UPDATE OF scope_id ON project_wake_settings WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER runners_scope_required BEFORE INSERT ON runners WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER runners_scope_fixed BEFORE UPDATE OF scope_id ON runners WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER wake_attempts_scope_required BEFORE INSERT ON wake_attempts WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER wake_attempts_scope_fixed BEFORE UPDATE OF scope_id ON wake_attempts WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER pending_wakes_scope_required BEFORE INSERT ON pending_wakes WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER pending_wakes_scope_fixed BEFORE UPDATE OF scope_id ON pending_wakes WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER project_delivery_scope_required BEFORE INSERT ON project_delivery WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_delivery_scope_fixed BEFORE UPDATE OF scope_id ON project_delivery WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_stages_scope_required BEFORE INSERT ON task_stages WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_stages_scope_fixed BEFORE UPDATE OF scope_id ON task_stages WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER delivery_signals_scope_required BEFORE INSERT ON delivery_signals WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_signals_scope_fixed BEFORE UPDATE OF scope_id ON delivery_signals WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER delivery_versions_scope_required BEFORE INSERT ON delivery_versions WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_versions_scope_fixed BEFORE UPDATE OF scope_id ON delivery_versions WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER delivery_hooks_scope_required BEFORE INSERT ON delivery_hooks WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_hooks_scope_fixed BEFORE UPDATE OF scope_id ON delivery_hooks WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_prs_scope_required BEFORE INSERT ON task_prs WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_prs_scope_fixed BEFORE UPDATE OF scope_id ON task_prs WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER pending_pr_merges_scope_required BEFORE INSERT ON pending_pr_merges WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER pending_pr_merges_scope_fixed BEFORE UPDATE OF scope_id ON pending_pr_merges WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER untracked_prs_scope_required BEFORE INSERT ON untracked_prs WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER untracked_prs_scope_fixed BEFORE UPDATE OF scope_id ON untracked_prs WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER review_findings_scope_required BEFORE INSERT ON review_findings WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER review_findings_scope_fixed BEFORE UPDATE OF scope_id ON review_findings WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER github_cache_scope_required BEFORE INSERT ON github_cache WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER github_cache_scope_fixed BEFORE UPDATE OF scope_id ON github_cache WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER github_health_scope_required BEFORE INSERT ON github_health WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER github_health_scope_fixed BEFORE UPDATE OF scope_id ON github_health WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER needs_you_hides_scope_required BEFORE INSERT ON needs_you_hides WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER needs_you_hides_scope_fixed BEFORE UPDATE OF scope_id ON needs_you_hides WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys = ON;
