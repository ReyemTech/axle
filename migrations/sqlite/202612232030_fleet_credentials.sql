-- Server-sealed provider API keys for Fleet. SQLite stores no subscription OAuth or auth files.
CREATE TABLE fleet_credentials (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    provider TEXT NOT NULL,
    config_version INTEGER NOT NULL,
    config_json TEXT NOT NULL DEFAULT '{}',
    status TEXT NOT NULL,
    sealed BLOB NOT NULL,
    key_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    PRIMARY KEY (scope_id, id)
);
CREATE TRIGGER fleet_credentials_scope_required BEFORE INSERT ON fleet_credentials WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_credentials_scope_fixed BEFORE UPDATE OF scope_id ON fleet_credentials WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_credential_bindings (
    scope_id TEXT NOT NULL DEFAULT '',
    credential_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    node_id TEXT,
    node_key TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, credential_id, harness, node_key),
    FOREIGN KEY (scope_id, credential_id) REFERENCES fleet_credentials(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id)
);
CREATE INDEX fleet_credential_bindings_lookup ON fleet_credential_bindings(scope_id, harness, node_id);
CREATE TRIGGER fleet_credential_bindings_scope_required BEFORE INSERT ON fleet_credential_bindings WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_credential_bindings_scope_fixed BEFORE UPDATE OF scope_id ON fleet_credential_bindings WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_credential_fetches (
    scope_id TEXT NOT NULL DEFAULT '',
    run_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    lease_epoch INTEGER NOT NULL,
    credential_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    config_version INTEGER NOT NULL,
    config_json TEXT NOT NULL,
    sealed BLOB NOT NULL,
    key_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    binding_node_id TEXT,
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, run_id),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id),
    FOREIGN KEY (scope_id, binding_node_id) REFERENCES fleet_nodes(scope_id, id),
    FOREIGN KEY (scope_id, credential_id) REFERENCES fleet_credentials(scope_id, id)
);
CREATE TRIGGER fleet_credential_fetches_scope_required BEFORE INSERT ON fleet_credential_fetches WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_credential_fetches_scope_fixed BEFORE UPDATE OF scope_id ON fleet_credential_fetches WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
