-- State that still lived in one process (horizontal scaling, step 7). Kept in step with
-- migrations/postgres/202612150614_replica_state.sql.
--
-- `admin_grants`: the owner grants `axl move`, `axl db backup`, `axl host rename` and
-- `axl github` ask for. Only hashes are stored (SHA-256, lowercase hex): `device_hash` of
-- the code the CLI polls with, `user_code_hash` of the code the owner types, `grant_hash` of
-- the issued grant. `expires_at` ends the request (10 minutes), `grant_expires_at` the grant
-- (an hour after it is issued). A row whose request and grant have both expired is deleted
-- when the next request starts.
--
-- `enrollments.last_polled_at`: the last device-flow poll answered `pending`, so a poll
-- sooner than the interval answers `slow_down`.
--
-- `github_health.token_expires_at`: the read token's expiry as GitHub last reported it, on
-- the `token` row.

CREATE TABLE admin_grants (
    scope_id          TEXT NOT NULL DEFAULT '',
    id                TEXT NOT NULL,
    purpose           TEXT NOT NULL CHECK (purpose IN ('move', 'host-rename', 'backup', 'github')),
    device_hash       TEXT NOT NULL,
    user_code_hash    TEXT NOT NULL,
    host              TEXT NOT NULL,
    ip                TEXT,
    state             TEXT NOT NULL CHECK (state IN ('pending', 'approved', 'denied', 'issued')),
    created_at        TEXT NOT NULL,
    expires_at        TEXT NOT NULL,
    grant_hash        TEXT,
    grant_expires_at  TEXT,
    PRIMARY KEY (scope_id, id)
);
CREATE UNIQUE INDEX admin_grants_device ON admin_grants (scope_id, device_hash);
CREATE UNIQUE INDEX admin_grants_user_code ON admin_grants (scope_id, user_code_hash);
CREATE UNIQUE INDEX admin_grants_grant ON admin_grants (scope_id, grant_hash);

CREATE TRIGGER admin_grants_scope_required BEFORE INSERT ON admin_grants WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER admin_grants_scope_fixed BEFORE UPDATE OF scope_id ON admin_grants WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

ALTER TABLE enrollments ADD COLUMN last_polled_at TEXT;
ALTER TABLE github_health ADD COLUMN token_expires_at TEXT;
