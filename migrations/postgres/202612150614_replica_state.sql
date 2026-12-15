-- State that still lived in one process (horizontal scaling, step 7). Kept in step with
-- migrations/sqlite/202612150614_replica_state.sql.
--
-- `admin_grants`: the owner grants `axl move`, `axl db backup`, `axl host rename` and
-- `axl github` ask for, so a request started on one replica can be approved, polled and used
-- on any other. Only hashes are stored (SHA-256, lowercase hex): `device_hash` of the code the
-- CLI polls with, `user_code_hash` of the code the owner types, `grant_hash` of the issued
-- grant. `expires_at` ends the request (10 minutes), `grant_expires_at` the grant (an hour
-- after it is issued). A row whose request and grant have both expired is deleted when the
-- next request starts. Scoped: `scope_id` defaults to the bound scope, row-level security is
-- enabled and forced under the `axl_scope` policy, and every key leads with `scope_id`.
--
-- `enrollments.last_polled_at`: the last device-flow poll answered `pending`, so a poll
-- sooner than the interval answers `slow_down` on every replica.
--
-- `github_health.token_expires_at`: the read token's expiry as GitHub last reported it, on
-- the `token` row, so every replica's UI shows it, not only the engine's.

SET LOCAL lock_timeout = '5s';

CREATE TABLE admin_grants (
    scope_id          uuid NOT NULL DEFAULT axl_current_scope(),
    id                uuid NOT NULL,
    purpose           text NOT NULL CHECK (purpose IN ('move', 'host-rename', 'backup', 'github')),
    device_hash       text NOT NULL,
    user_code_hash    text NOT NULL,
    host              text NOT NULL,
    ip                text,
    state             text NOT NULL CHECK (state IN ('pending', 'approved', 'denied', 'issued')),
    created_at        timestamptz NOT NULL,
    expires_at        timestamptz NOT NULL,
    grant_hash        text,
    grant_expires_at  timestamptz,
    PRIMARY KEY (scope_id, id)
);
CREATE UNIQUE INDEX admin_grants_device ON admin_grants (scope_id, device_hash);
CREATE UNIQUE INDEX admin_grants_user_code ON admin_grants (scope_id, user_code_hash);
CREATE UNIQUE INDEX admin_grants_grant ON admin_grants (scope_id, grant_hash);

ALTER TABLE admin_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE admin_grants FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON admin_grants
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE enrollments ADD COLUMN last_polled_at timestamptz;
ALTER TABLE github_health ADD COLUMN token_expires_at timestamptz;
