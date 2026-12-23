-- no-transaction
-- axl:rebuild widens the `tokens.kind` CHECK and the `enrollments.purpose` CHECK with `operator`; SQLite cannot change a CHECK in place, so both tables are rebuilt keeping every column, index and trigger.
-- Operator tokens (docs/superpowers/specs/2026-12-23-public-operator-api-design.md), SQLite
-- flavour. Kept in step with migrations/postgres/202612232350_rebuild_token_kinds.sql.
--
-- The create-copy-drop-rename procedure of 202612200510_rebuild_tasks_backlog. Foreign keys
-- must be off while an old table is dropped, and `PRAGMA foreign_keys` is a no-op inside a
-- transaction, so this migration runs outside sqlx's transaction and opens its own. Each new
-- table is a pure copy, its columns in their order: `tokens` (with `replaced_by`, `kind`,
-- `expires_at`) and `enrollments` (with `scope_id`, `last_polled_at`, `purpose`), the
-- UNIQUE columns, `enrollments_status_expiry` and both enrollment scope triggers.
-- References to `tokens(id)` name the table, so they follow the rename. The new `role`
-- columns come in the next, additive migration.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

CREATE TABLE tokens_new (
    id            TEXT PRIMARY KEY,
    label         TEXT NOT NULL,
    hash          TEXT NOT NULL UNIQUE,
    created_at    TEXT NOT NULL,
    last_used_at  TEXT,
    revoked_at    TEXT,
    replaced_by   TEXT REFERENCES tokens(id),
    kind          TEXT NOT NULL DEFAULT 'agent'
                  CHECK (kind IN ('agent', 'node', 'run', 'operator')),
    expires_at    TEXT
);

INSERT INTO tokens_new
    (id, label, hash, created_at, last_used_at, revoked_at, replaced_by, kind, expires_at)
SELECT id, label, hash, created_at, last_used_at, revoked_at, replaced_by, kind, expires_at
  FROM tokens;

DROP TABLE tokens;
ALTER TABLE tokens_new RENAME TO tokens;

CREATE TABLE enrollments_new (
    id              TEXT PRIMARY KEY,
    kind            TEXT NOT NULL CHECK (kind IN ('code', 'device')),
    secret_hash     TEXT NOT NULL UNIQUE,
    user_code_hash  TEXT UNIQUE,
    label           TEXT NOT NULL,
    host            TEXT NOT NULL,
    status          TEXT NOT NULL
                    CHECK (status IN ('pending', 'approved', 'consumed', 'expired', 'denied')),
    token_id        TEXT REFERENCES tokens(id),
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    approved_at     TEXT,
    requester_ip    TEXT,
    scope_id        TEXT NOT NULL DEFAULT '',
    last_polled_at  TEXT,
    purpose         TEXT NOT NULL DEFAULT 'agent'
                    CHECK (purpose IN ('agent', 'node', 'operator'))
);

INSERT INTO enrollments_new
    (id, kind, secret_hash, user_code_hash, label, host, status, token_id, created_at,
     expires_at, approved_at, requester_ip, scope_id, last_polled_at, purpose)
SELECT id, kind, secret_hash, user_code_hash, label, host, status, token_id, created_at,
       expires_at, approved_at, requester_ip, scope_id, last_polled_at, purpose
  FROM enrollments;

DROP TABLE enrollments;
ALTER TABLE enrollments_new RENAME TO enrollments;

CREATE INDEX enrollments_status_expiry ON enrollments (scope_id, status, expires_at);

CREATE TRIGGER enrollments_scope_required BEFORE INSERT ON enrollments WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER enrollments_scope_fixed BEFORE UPDATE OF scope_id ON enrollments WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys = ON;
