-- Web UI sessions and the shared request limits (horizontal scaling, step 4). Kept in step
-- with migrations/postgres/202612150037_ui_sessions_rate_buckets.sql.
--
-- `ui_sessions`: one row per signed-in UI session. `id` is the SHA-256 (lowercase hex) of
-- the cookie value, never the value itself. `identity` is who signed in (`admin`, the
-- trusted header's user, or `anonymous` with no sign-in). `realm` binds the session
-- to the sign-in rules it started under (`ui::session_realm`): one started with no sign-in,
-- or under another admin secret or trusted header, is not accepted after a change. A session lives until
-- `expires_at` (12 hours after login); expired rows are deleted when the next session
-- starts.
--
-- `rate_buckets`: the login, enroll and webhook limits' token buckets, one per limiter and
-- client key (an IP address, a hook). `tokens` is what the bucket held at `at_ms` (Unix
-- milliseconds from the server's clock); `granted` is whether the last request took one.
-- A bucket idle long enough to be full again is deleted.

CREATE TABLE ui_sessions (
    scope_id    TEXT NOT NULL DEFAULT '',
    id          TEXT NOT NULL,
    identity    TEXT NOT NULL,
    realm       TEXT NOT NULL,
    csrf        TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    last_seen   TEXT NOT NULL,
    expires_at  TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX ui_sessions_expires ON ui_sessions (scope_id, expires_at);

CREATE TRIGGER ui_sessions_scope_required BEFORE INSERT ON ui_sessions WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER ui_sessions_scope_fixed BEFORE UPDATE OF scope_id ON ui_sessions WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE rate_buckets (
    scope_id  TEXT NOT NULL DEFAULT '',
    limiter   TEXT NOT NULL,
    key       TEXT NOT NULL,
    tokens    REAL NOT NULL,
    at_ms     INTEGER NOT NULL,
    granted   INTEGER NOT NULL CHECK (granted IN (0, 1)),
    PRIMARY KEY (scope_id, limiter, key)
);
CREATE INDEX rate_buckets_idle ON rate_buckets (scope_id, limiter, at_ms);

CREATE TRIGGER rate_buckets_scope_required BEFORE INSERT ON rate_buckets WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER rate_buckets_scope_fixed BEFORE UPDATE OF scope_id ON rate_buckets WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
