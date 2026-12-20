-- Registry plumbing: immutable config snapshots and extension registry state.
SET LOCAL lock_timeout = '5s';
CREATE TABLE config_snapshots (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL,
    project_id uuid, source_id uuid, commit_sha text NOT NULL, path text NOT NULL,
    blob_sha text, parsed_json jsonb, errors jsonb NOT NULL DEFAULT '[]', state text NOT NULL,
    created_at timestamptz NOT NULL, PRIMARY KEY (scope_id, id)
);
CREATE INDEX config_snapshots_scope_commit ON config_snapshots(scope_id, commit_sha);
CREATE TABLE config_blobs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), sha text NOT NULL, content bytea NOT NULL,
    size bigint NOT NULL, created_at timestamptz NOT NULL, PRIMARY KEY (scope_id, sha)
);
CREATE TABLE snapshot_files (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), snapshot_id uuid NOT NULL,
    path text NOT NULL, blob_sha text NOT NULL, PRIMARY KEY (scope_id, snapshot_id, path),
    FOREIGN KEY (scope_id, snapshot_id) REFERENCES config_snapshots(scope_id, id),
    FOREIGN KEY (scope_id, blob_sha) REFERENCES config_blobs(scope_id, sha)
);
CREATE INDEX snapshot_files_scope_blob ON snapshot_files(scope_id, blob_sha);
CREATE TABLE pending_changes (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL, kind text NOT NULL,
    subject text NOT NULL, from_value jsonb, to_value jsonb, snapshot_id uuid,
    state text NOT NULL CHECK (state IN ('open', 'approved', 'rejected', 'superseded')),
    decided_by text, decided_at timestamptz, created_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, snapshot_id) REFERENCES config_snapshots(scope_id, id)
);
CREATE INDEX pending_changes_scope_state ON pending_changes(scope_id, state, created_at);
CREATE TABLE extension_registries (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL, forge text NOT NULL,
    host text NOT NULL, repo text NOT NULL, commit_sha text, state text NOT NULL,
    created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id), UNIQUE (scope_id, forge, host, repo)
);
CREATE INDEX extension_registries_scope_state ON extension_registries(scope_id, state);
CREATE TABLE extension_approvals (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), project_id uuid NOT NULL,
    registry_id uuid NOT NULL, name text NOT NULL, version text NOT NULL, checksum text NOT NULL,
    permissions jsonb NOT NULL DEFAULT '[]', mode text NOT NULL CHECK (mode IN ('shadow', 'live')),
    state text NOT NULL, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, project_id, registry_id, name, version),
    FOREIGN KEY (scope_id, registry_id) REFERENCES extension_registries(scope_id, id)
);
CREATE INDEX extension_approvals_scope_project ON extension_approvals(scope_id, project_id, state);
CREATE TABLE extension_audit (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL, project_id uuid,
    registry_id uuid, extension_name text, action text NOT NULL, outcome text, actor text,
    created_at timestamptz NOT NULL, PRIMARY KEY (scope_id, id)
);
CREATE INDEX extension_audit_scope_time ON extension_audit(scope_id, created_at);
DO $$ DECLARE t text; BEGIN
  FOREACH t IN ARRAY ARRAY['config_snapshots','config_blobs','snapshot_files','pending_changes','extension_registries','extension_approvals','extension_audit'] LOOP
    EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
    EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
    EXECUTE format('CREATE POLICY axl_scope ON %I USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope())', t);
  END LOOP;
END $$;
