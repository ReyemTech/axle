-- `axl effects retry` uses the same short-lived owner grant as other admin actions.
-- axl:rebuild SQLite needs to recreate the CHECK constraint; every grant column and row is retained.
CREATE TABLE admin_grants_effects (
    scope_id          TEXT NOT NULL DEFAULT '',
    id                TEXT NOT NULL,
    purpose           TEXT NOT NULL CHECK (purpose IN ('move', 'host-rename', 'backup', 'github', 'effects')),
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

INSERT INTO admin_grants_effects
    (scope_id, id, purpose, device_hash, user_code_hash, host, ip, state, created_at,
     expires_at, grant_hash, grant_expires_at)
SELECT scope_id, id, purpose, device_hash, user_code_hash, host, ip, state, created_at,
       expires_at, grant_hash, grant_expires_at
  FROM admin_grants;

DROP TABLE admin_grants;
ALTER TABLE admin_grants_effects RENAME TO admin_grants;
CREATE UNIQUE INDEX admin_grants_device ON admin_grants (scope_id, device_hash);
CREATE UNIQUE INDEX admin_grants_user_code ON admin_grants (scope_id, user_code_hash);
CREATE UNIQUE INDEX admin_grants_grant ON admin_grants (scope_id, grant_hash);

CREATE TRIGGER admin_grants_scope_required BEFORE INSERT ON admin_grants WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER admin_grants_scope_fixed BEFORE UPDATE OF scope_id ON admin_grants WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
