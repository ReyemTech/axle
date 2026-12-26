-- Secret-free, append-only audit trail for owner changes to Fleet credentials and bindings.
CREATE TABLE fleet_credential_audit (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('create', 'rotate', 'bind', 'unbind')),
    actor TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    config_version INTEGER NOT NULL,
    harness TEXT,
    node_id TEXT,
    at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX fleet_credential_audit_time ON fleet_credential_audit(scope_id, at, id);
CREATE TRIGGER fleet_credential_audit_scope_required BEFORE INSERT ON fleet_credential_audit WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_credential_audit_scope_fixed BEFORE UPDATE OF scope_id ON fleet_credential_audit WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER fleet_credential_audit_no_update BEFORE UPDATE ON fleet_credential_audit BEGIN SELECT RAISE(ABORT, 'credential audit is append-only'); END;
CREATE TRIGGER fleet_credential_audit_no_delete BEFORE DELETE ON fleet_credential_audit BEGIN SELECT RAISE(ABORT, 'credential audit is append-only'); END;
