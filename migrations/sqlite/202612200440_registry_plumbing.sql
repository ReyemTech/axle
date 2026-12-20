-- Registry plumbing: immutable config snapshots and extension registry state.
CREATE TABLE config_snapshots (
    scope_id TEXT NOT NULL,
    id TEXT NOT NULL,
    project_id TEXT,
    source_id TEXT,
    commit_sha TEXT NOT NULL,
    path TEXT NOT NULL,
    blob_sha TEXT,
    parsed_json TEXT,
    errors TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX config_snapshots_scope_commit ON config_snapshots(scope_id, commit_sha);
CREATE TRIGGER config_snapshots_scope_required BEFORE INSERT ON config_snapshots WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER config_snapshots_scope_fixed BEFORE UPDATE OF scope_id ON config_snapshots WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE config_blobs (
    scope_id TEXT NOT NULL,
    sha TEXT NOT NULL,
    content BLOB NOT NULL,
    size INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, sha)
);
CREATE TRIGGER config_blobs_scope_required BEFORE INSERT ON config_blobs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER config_blobs_scope_fixed BEFORE UPDATE OF scope_id ON config_blobs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE snapshot_files (
    scope_id TEXT NOT NULL,
    snapshot_id TEXT NOT NULL,
    path TEXT NOT NULL,
    blob_sha TEXT NOT NULL,
    PRIMARY KEY (scope_id, snapshot_id, path),
    FOREIGN KEY (scope_id, snapshot_id) REFERENCES config_snapshots(scope_id, id),
    FOREIGN KEY (scope_id, blob_sha) REFERENCES config_blobs(scope_id, sha)
);
CREATE INDEX snapshot_files_scope_blob ON snapshot_files(scope_id, blob_sha);
CREATE TRIGGER snapshot_files_scope_required BEFORE INSERT ON snapshot_files WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER snapshot_files_scope_fixed BEFORE UPDATE OF scope_id ON snapshot_files WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE pending_changes (
    scope_id TEXT NOT NULL,
    id TEXT NOT NULL,
    kind TEXT NOT NULL,
    subject TEXT NOT NULL,
    from_value TEXT,
    to_value TEXT,
    snapshot_id TEXT,
    state TEXT NOT NULL CHECK (state IN ('open', 'approved', 'rejected', 'superseded')),
    decided_by TEXT,
    decided_at TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, snapshot_id) REFERENCES config_snapshots(scope_id, id)
);
CREATE INDEX pending_changes_scope_state ON pending_changes(scope_id, state, created_at);
CREATE TRIGGER pending_changes_scope_required BEFORE INSERT ON pending_changes WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER pending_changes_scope_fixed BEFORE UPDATE OF scope_id ON pending_changes WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE extension_registries (
    scope_id TEXT NOT NULL,
    id TEXT NOT NULL,
    forge TEXT NOT NULL,
    host TEXT NOT NULL,
    repo TEXT NOT NULL,
    commit_sha TEXT,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id),
    UNIQUE (scope_id, forge, host, repo)
);
CREATE INDEX extension_registries_scope_state ON extension_registries(scope_id, state);
CREATE TRIGGER extension_registries_scope_required BEFORE INSERT ON extension_registries WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER extension_registries_scope_fixed BEFORE UPDATE OF scope_id ON extension_registries WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE extension_approvals (
    scope_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    registry_id TEXT NOT NULL,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    checksum TEXT NOT NULL,
    permissions TEXT NOT NULL DEFAULT '[]',
    mode TEXT NOT NULL CHECK (mode IN ('shadow', 'live')),
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, project_id, registry_id, name, version),
    FOREIGN KEY (scope_id, registry_id) REFERENCES extension_registries(scope_id, id)
);
CREATE INDEX extension_approvals_scope_project ON extension_approvals(scope_id, project_id, state);
CREATE TRIGGER extension_approvals_scope_required BEFORE INSERT ON extension_approvals WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER extension_approvals_scope_fixed BEFORE UPDATE OF scope_id ON extension_approvals WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE extension_audit (
    scope_id TEXT NOT NULL,
    id TEXT NOT NULL,
    project_id TEXT,
    registry_id TEXT,
    extension_name TEXT,
    action TEXT NOT NULL,
    outcome TEXT,
    actor TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX extension_audit_scope_time ON extension_audit(scope_id, created_at);
CREATE TRIGGER extension_audit_scope_required BEFORE INSERT ON extension_audit WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER extension_audit_scope_fixed BEFORE UPDATE OF scope_id ON extension_audit WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
