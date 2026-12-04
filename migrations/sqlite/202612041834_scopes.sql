-- Scopes (docs/superpowers/specs/2026-11-29-scoped-storage-design.md §2.2, §3.1), SQLite
-- flavour. Kept in step with migrations/postgres/202612041834_scopes.sql.
--
-- Three unscoped tables: `scopes` (every scope; a SQLite database holds exactly one,
-- `default`), `scope_keys` (token, enrollment and hook hashes mapped to their scope, written
-- in the same transaction as the row) and `token_grants` (the scopes each server-level token
-- may use). The default scope's id is a UUIDv7 built here from the clock and random bytes,
-- because migrations run before any Rust.

CREATE TABLE scopes (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    state       TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'disabled')),
    created_at  TEXT NOT NULL,
    disabled_at TEXT
);

CREATE TABLE scope_keys (
    kind     TEXT NOT NULL CHECK (kind IN ('token', 'enroll_secret', 'enroll_user_code', 'hook')),
    hash     TEXT NOT NULL,
    scope_id TEXT NOT NULL REFERENCES scopes(id),
    PRIMARY KEY (kind, hash)
);
CREATE INDEX scope_keys_scope ON scope_keys (scope_id);

CREATE TABLE token_grants (
    token_id   TEXT NOT NULL REFERENCES tokens(id),
    scope_id   TEXT NOT NULL REFERENCES scopes(id),
    granted_at TEXT NOT NULL,
    PRIMARY KEY (token_id, scope_id)
);
CREATE INDEX token_grants_scope ON token_grants (scope_id, token_id);

-- UUIDv7 as hyphenated lowercase text: 48 bits of Unix milliseconds, the version nibble 7,
-- 12 random bits, the variant (8, 9, a or b), then 62 more random bits. The timestamp is the
-- fixed-width UTC text the store writes (`2026-11-27T09:00:00.000000Z`).
INSERT INTO scopes (id, name, state, created_at)
SELECT substr(t, 1, 8) || '-' || substr(t, 9, 4) || '-7' || substr(r, 1, 3) || '-'
       || substr('89ab', (abs(random()) % 4) + 1, 1) || substr(r, 4, 3) || '-'
       || substr(r, 7, 12),
       'default', 'active', strftime('%Y-%m-%dT%H:%M:%f000Z', 'now')
  FROM (SELECT printf('%012x', CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)) AS t,
               lower(hex(randomblob(10))) AS r);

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
