-- The workspace config repo of a scope (one per scope): the repository `axle.toml` is read
-- from, its branch, whether its merges are trusted, and the sync state. `pending_commit`
-- is set by a push to the branch and cleared by the sync that reads it: the row is the
-- queue. `sync_lease` (a token, until `sync_lease_until`) lets one sync
-- run at a time and fences an expired or re-bound one's writes.
CREATE TABLE config_bindings (
    scope_id TEXT NOT NULL,
    repo_id INTEGER NOT NULL,
    repo TEXT NOT NULL,
    branch TEXT NOT NULL,
    trust_merges INTEGER NOT NULL DEFAULT 0,
    pending_commit TEXT,
    synced_commit TEXT,
    last_error TEXT,
    synced_at TEXT,
    sync_lease TEXT,
    sync_lease_until TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id)
);
CREATE TRIGGER config_bindings_scope_required BEFORE INSERT ON config_bindings WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER config_bindings_scope_fixed BEFORE UPDATE OF scope_id ON config_bindings WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
