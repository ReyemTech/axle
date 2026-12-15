-- Web UI sessions and the shared request limits (horizontal scaling, step 4). Kept in step
-- with migrations/sqlite/202612150037_ui_sessions_rate_buckets.sql.
--
-- `ui_sessions`: one row per signed-in UI session, so a login on one replica works on every
-- other. `id` is the SHA-256 (lowercase hex) of the cookie value, never the value itself.
-- `identity` is who signed in (`admin`, the trusted header's user, or `anonymous` with no
-- sign-in). `realm` binds
-- the session to the sign-in rules it started under (`ui::session_realm`): one started with
-- no sign-in, or under another admin secret or trusted header, is not accepted after a
-- change. A session lives until `expires_at` (12 hours after login); expired rows are
-- deleted when the next session starts.
--
-- `rate_buckets`: the login, enroll and webhook limits' token buckets, one per limiter and
-- client key (an IP address, a hook). `tokens` is what the bucket held at `at_ms` (Unix
-- milliseconds from the server's clock); `granted` is whether the last request took one.
-- A bucket idle long enough to be full again is deleted.
--
-- Both are scoped: `scope_id` defaults to the bound scope, row-level security is enabled
-- and forced under the `axl_scope` policy, and every key and index leads with `scope_id`.
-- Nothing references them and they reference nothing.

SET LOCAL lock_timeout = '5s';

CREATE TABLE ui_sessions (
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    id          text NOT NULL,
    identity    text NOT NULL,
    realm       text NOT NULL,
    csrf        text NOT NULL,
    created_at  timestamptz NOT NULL,
    last_seen   timestamptz NOT NULL,
    expires_at  timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX ui_sessions_expires ON ui_sessions (scope_id, expires_at);

ALTER TABLE ui_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE ui_sessions FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON ui_sessions
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE rate_buckets (
    scope_id  uuid NOT NULL DEFAULT axl_current_scope(),
    limiter   text NOT NULL,
    key       text NOT NULL,
    tokens    double precision NOT NULL,
    at_ms     bigint NOT NULL,
    granted   boolean NOT NULL,
    PRIMARY KEY (scope_id, limiter, key)
);
CREATE INDEX rate_buckets_idle ON rate_buckets (scope_id, limiter, at_ms);

ALTER TABLE rate_buckets ENABLE ROW LEVEL SECURITY;
ALTER TABLE rate_buckets FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON rate_buckets
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
