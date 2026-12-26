-- Server-sealed provider API keys for Fleet. No subscription OAuth or auth files.
SET LOCAL lock_timeout = '5s';
CREATE TABLE fleet_credentials (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id text NOT NULL,
    provider text NOT NULL,
    config_version bigint NOT NULL,
    config_json jsonb NOT NULL DEFAULT '{}',
    status text NOT NULL,
    sealed bytea NOT NULL,
    key_id text NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz,
    PRIMARY KEY (scope_id, id)
);
ALTER TABLE fleet_credentials ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_credentials FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_credentials USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_credential_bindings (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    credential_id text NOT NULL,
    harness text NOT NULL,
    node_id uuid,
    node_key uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
    PRIMARY KEY (scope_id, credential_id, harness, node_key),
    FOREIGN KEY (scope_id, credential_id) REFERENCES fleet_credentials(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id)
);
CREATE INDEX fleet_credential_bindings_lookup ON fleet_credential_bindings(scope_id, harness, node_id);
ALTER TABLE fleet_credential_bindings ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_credential_bindings FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_credential_bindings USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_credential_fetches (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    run_id uuid NOT NULL,
    node_id uuid NOT NULL,
    lease_epoch bigint NOT NULL,
    credential_id text NOT NULL,
    provider text NOT NULL,
    config_version bigint NOT NULL,
    config_json jsonb NOT NULL,
    sealed bytea NOT NULL,
    key_id text NOT NULL,
    harness text NOT NULL,
    binding_node_id uuid,
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, run_id),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id),
    FOREIGN KEY (scope_id, binding_node_id) REFERENCES fleet_nodes(scope_id, id),
    FOREIGN KEY (scope_id, credential_id) REFERENCES fleet_credentials(scope_id, id)
);
ALTER TABLE fleet_credential_fetches ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_credential_fetches FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_credential_fetches USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
