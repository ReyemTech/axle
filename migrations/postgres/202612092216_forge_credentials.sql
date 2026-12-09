-- Forge credentials (delivery engine step 2), Postgres flavour. Kept in step with
-- migrations/sqlite/202612092216_forge_credentials.sql.
--
-- `forge_accounts`: an App installation (or a forge's group or workspace) bound to this scope,
-- with the repositories, permissions and events it grants. Not secret.
-- `forge_credentials`: stored credentials (`pat` per purpose, or the `app` secrets), each an
-- opaque sealed value (base64 text) and the id of the key that sealed it. The cipher lives in
-- the code, not the schema. A revoked row keeps its metadata and loses its sealed value.
--
-- Both tables are scoped: `scope_id` defaults to the bound scope, row-level security is
-- enabled and forced under the `axl_scope` policy. Neither references another table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE forge_accounts (
    scope_id       uuid NOT NULL DEFAULT axl_current_scope(),
    id             uuid PRIMARY KEY,
    forge          text NOT NULL,
    host           text NOT NULL,
    external_id    text NOT NULL,
    account_login  text NOT NULL,
    account_kind   text NOT NULL,
    app_id         text NOT NULL,
    repo_selection text NOT NULL CHECK (repo_selection IN ('all', 'selected')),
    repositories   jsonb NOT NULL DEFAULT '[]',
    permissions    jsonb NOT NULL DEFAULT '{}',
    events         jsonb NOT NULL DEFAULT '[]',
    status         text NOT NULL CHECK (status IN ('active', 'suspended', 'removed')),
    binding        text NOT NULL CHECK (binding IN ('auto', 'state')),
    bound_at       timestamptz NOT NULL,
    refreshed_at   timestamptz NOT NULL,
    created_at     timestamptz NOT NULL,
    updated_at     timestamptz NOT NULL,
    UNIQUE (scope_id, forge, host, external_id)
);

CREATE TABLE forge_credentials (
    scope_id      uuid NOT NULL DEFAULT axl_current_scope(),
    id            uuid PRIMARY KEY,
    forge         text NOT NULL,
    host          text NOT NULL,
    kind          text NOT NULL CHECK (kind IN ('pat', 'app')),
    purpose       text NOT NULL CHECK (purpose IN ('read', 'merge', 'any')),
    sealed        text NOT NULL,
    key_id        text NOT NULL,
    last4         text,
    account_login text,
    permissions   jsonb,
    expires_at    timestamptz,
    last_used_at  timestamptz,
    status        text NOT NULL CHECK (status IN ('active', 'invalid', 'revoked')),
    status_reason text,
    created_by    text NOT NULL,
    created_at    timestamptz NOT NULL,
    updated_at    timestamptz NOT NULL,
    CHECK ((kind = 'app') = (purpose = 'any')),
    CHECK (status <> 'revoked' OR sealed = '')
);
-- One current (active or invalid) credential per slot; revoked rows are history.
CREATE UNIQUE INDEX forge_credentials_current
    ON forge_credentials (scope_id, forge, host, kind, purpose) WHERE status <> 'revoked';
CREATE INDEX forge_credentials_scope ON forge_credentials (scope_id, created_at);

ALTER TABLE forge_accounts ENABLE ROW LEVEL SECURITY;
ALTER TABLE forge_accounts FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON forge_accounts
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE forge_credentials ENABLE ROW LEVEL SECURITY;
ALTER TABLE forge_credentials FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON forge_credentials
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
