-- Scopes (docs/superpowers/specs/2026-11-29-scoped-storage-design.md §2.2, §3.1), PostgreSQL
-- flavour. Kept in step with migrations/sqlite/202612041834_scopes.sql.
--
-- Three unscoped tables (no row-level security, no `scope_id` filter):
-- - `scopes`: every scope. A database starts with one, `default`, whose id is a UUIDv7 built
--   here from the clock and random bytes (migrations run before any Rust, so this is the one
--   place the time comes from SQL).
-- - `scope_keys`: token, enrollment and hook hashes mapped to their scope, for the lookups that
--   run before a request knows its scope. Written in the same transaction as the row.
-- - `token_grants`: the scopes each token may use. Tokens are server-level: a request names
--   its scope in `X-Axl-Scope` and is accepted only for a granted one.
--
-- `axl_current_scope()` reads the scope a store transaction bound with
-- `set_config('axl.scope_id', …, true)` and raises 42501 when none is set, so a statement that
-- skips the scope fails instead of writing into the wrong one.

CREATE TABLE scopes (
    id          uuid PRIMARY KEY,
    name        text NOT NULL UNIQUE,
    state       text NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'disabled')),
    created_at  timestamptz NOT NULL,
    disabled_at timestamptz
);

CREATE TABLE scope_keys (
    kind     text NOT NULL CHECK (kind IN ('token', 'enroll_secret', 'enroll_user_code', 'hook')),
    hash     text NOT NULL,
    scope_id uuid NOT NULL REFERENCES scopes(id),
    PRIMARY KEY (kind, hash)
);
CREATE INDEX scope_keys_scope ON scope_keys (scope_id);

CREATE TABLE token_grants (
    token_id   uuid NOT NULL REFERENCES tokens(id),
    scope_id   uuid NOT NULL REFERENCES scopes(id),
    granted_at timestamptz NOT NULL,
    PRIMARY KEY (token_id, scope_id)
);
CREATE INDEX token_grants_scope ON token_grants (scope_id, token_id);

-- UUIDv7: the random bytes of a v4 with the first 48 bits replaced by the Unix time in
-- milliseconds, and the version nibble moved from 4 to 7 (bits 52 and 53 set).
INSERT INTO scopes (id, name, state, created_at)
SELECT encode(
           set_bit(set_bit(
               overlay(uuid_send(gen_random_uuid())
                       PLACING substring(int8send(floor(extract(epoch FROM clock_timestamp())
                                                        * 1000)::bigint) FROM 3)
                       FROM 1 FOR 6),
               52, 1), 53, 1),
           'hex')::uuid,
       'default', 'active', now();

INSERT INTO scope_keys (kind, hash, scope_id)
SELECT 'token', hash, (SELECT id FROM scopes) FROM tokens WHERE revoked_at IS NULL;
INSERT INTO scope_keys (kind, hash, scope_id)
SELECT 'enroll_secret', secret_hash, (SELECT id FROM scopes) FROM enrollments;
INSERT INTO scope_keys (kind, hash, scope_id)
SELECT 'enroll_user_code', user_code_hash, (SELECT id FROM scopes)
  FROM enrollments WHERE user_code_hash IS NOT NULL;
INSERT INTO scope_keys (kind, hash, scope_id)
SELECT 'hook', hook_id, (SELECT id FROM scopes) FROM delivery_hooks;

INSERT INTO token_grants (token_id, scope_id, granted_at)
SELECT id, (SELECT id FROM scopes), created_at FROM tokens;

CREATE FUNCTION axl_current_scope() RETURNS uuid LANGUAGE plpgsql STABLE AS $$
DECLARE v text := current_setting('axl.scope_id', true);
BEGIN
    -- '' : a session that set it in an earlier transaction.
    IF v IS NULL OR v = '' THEN
        RAISE EXCEPTION 'axl.scope_id is not set' USING ERRCODE = '42501';
    END IF;
    RETURN v::uuid;
END $$;
