-- Forge credentials (delivery engine step 2), SQLite flavour. Kept in step with
-- migrations/postgres/202612092216_forge_credentials.sql.
--
-- `forge_accounts`: an App installation (or a forge's group or workspace) bound to this scope,
-- with the repositories, permissions and events it grants. Not secret.
-- `forge_credentials`: stored credentials (`pat` per purpose, or the `app` secrets), each an
-- opaque sealed value (base64 text) and the id of the key that sealed it. The cipher lives in
-- the code, not the schema. A revoked row keeps its metadata and loses its sealed value.

CREATE TABLE forge_accounts (
    scope_id       TEXT NOT NULL DEFAULT '',
    id             TEXT PRIMARY KEY,
    forge          TEXT NOT NULL,
    host           TEXT NOT NULL,
    external_id    TEXT NOT NULL,
    account_login  TEXT NOT NULL,
    account_kind   TEXT NOT NULL,
    app_id         TEXT NOT NULL,
    repo_selection TEXT NOT NULL CHECK (repo_selection IN ('all', 'selected')),
    repositories   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(repositories)),
    permissions    TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(permissions)),
    events         TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(events)),
    status         TEXT NOT NULL CHECK (status IN ('active', 'suspended', 'removed')),
    binding        TEXT NOT NULL CHECK (binding IN ('auto', 'state')),
    bound_at       TEXT NOT NULL,
    refreshed_at   TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    UNIQUE (scope_id, forge, host, external_id)
);

CREATE TABLE forge_credentials (
    scope_id      TEXT NOT NULL DEFAULT '',
    id            TEXT PRIMARY KEY,
    forge         TEXT NOT NULL,
    host          TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('pat', 'app')),
    purpose       TEXT NOT NULL CHECK (purpose IN ('read', 'merge', 'any')),
    sealed        TEXT NOT NULL,
    key_id        TEXT NOT NULL,
    last4         TEXT,
    account_login TEXT,
    permissions   TEXT CHECK (permissions IS NULL OR json_valid(permissions)),
    expires_at    TEXT,
    last_used_at  TEXT,
    status        TEXT NOT NULL CHECK (status IN ('active', 'invalid', 'revoked')),
    status_reason TEXT,
    created_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    CHECK ((kind = 'app') = (purpose = 'any')),
    CHECK (status <> 'revoked' OR sealed = '')
);
-- One current (active or invalid) credential per slot; revoked rows are history.
CREATE UNIQUE INDEX forge_credentials_current
    ON forge_credentials (scope_id, forge, host, kind, purpose) WHERE status <> 'revoked';
CREATE INDEX forge_credentials_scope ON forge_credentials (scope_id, created_at);

CREATE TRIGGER forge_accounts_scope_required BEFORE INSERT ON forge_accounts WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER forge_accounts_scope_fixed BEFORE UPDATE OF scope_id ON forge_accounts WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER forge_credentials_scope_required BEFORE INSERT ON forge_credentials WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER forge_credentials_scope_fixed BEFORE UPDATE OF scope_id ON forge_credentials WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
