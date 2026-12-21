-- The workspace config repo of a scope (one per scope): the repository `axle.toml` is read
-- from, its branch, whether its merges are trusted, and the sync state. `pending_commit`
-- is set by a push to the branch and cleared by the sync that reads it: the row is the
-- queue. `sync_lease` (a token, until `sync_lease_until`) lets one sync
-- run at a time and fences an expired or re-bound one's writes.
SET LOCAL lock_timeout = '5s';
CREATE TABLE config_bindings (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), repo_id bigint NOT NULL,
    repo text NOT NULL, branch text NOT NULL, trust_merges boolean NOT NULL DEFAULT false,
    pending_commit text, synced_commit text, last_error text, synced_at timestamptz,
    sync_lease text, sync_lease_until timestamptz,
    created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id)
);
ALTER TABLE config_bindings ENABLE ROW LEVEL SECURITY;
ALTER TABLE config_bindings FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON config_bindings USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
