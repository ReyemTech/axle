-- Secret-free, append-only audit trail for owner changes to Fleet credentials and bindings.
CREATE TABLE fleet_credential_audit (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    action text NOT NULL CHECK (action IN ('create', 'rotate', 'bind', 'unbind')),
    actor text NOT NULL,
    credential_id text NOT NULL,
    provider text NOT NULL,
    config_version bigint NOT NULL,
    harness text,
    node_id uuid,
    at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX fleet_credential_audit_time ON fleet_credential_audit(scope_id, at, id);
ALTER TABLE fleet_credential_audit ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_credential_audit FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_credential_audit USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
CREATE FUNCTION reject_fleet_credential_audit_mutation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE'
       AND current_setting('axl.purge_scope', true) = OLD.scope_id::text THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'fleet credential audit is append-only' USING ERRCODE = '42501';
    RETURN NULL;
END;
$$;
CREATE TRIGGER fleet_credential_audit_no_update_or_delete
BEFORE UPDATE OR DELETE ON fleet_credential_audit
FOR EACH ROW EXECUTE FUNCTION reject_fleet_credential_audit_mutation();
