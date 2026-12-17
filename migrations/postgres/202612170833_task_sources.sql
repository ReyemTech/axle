-- Neutral task source bindings, idempotency references and retryable outbound effects.
SET LOCAL lock_timeout = '5s';
CREATE TABLE project_task_sources (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), project_id uuid NOT NULL,
    source text NOT NULL, host text NOT NULL, external_project_id text NOT NULL,
    enabled boolean NOT NULL DEFAULT false, trigger text NOT NULL, config_json jsonb NOT NULL DEFAULT '{}',
    updated_at timestamptz NOT NULL, PRIMARY KEY(scope_id, project_id, source, host),
    FOREIGN KEY(scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE INDEX project_task_sources_scope ON project_task_sources(scope_id, source, host);
CREATE TABLE external_refs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), source text NOT NULL, host text NOT NULL,
    external_id text NOT NULL, task_id uuid NOT NULL,
    project_id uuid NOT NULL, canonical_url text NOT NULL,
    metadata_json jsonb NOT NULL DEFAULT '{}', created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY(scope_id, source, host, external_id),
    FOREIGN KEY(scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY(scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE INDEX external_refs_task ON external_refs(scope_id, task_id);
CREATE TABLE task_source_effects (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL, source text NOT NULL, host text NOT NULL,
    external_id text NOT NULL, effect_key text NOT NULL, kind text NOT NULL,
    payload_json jsonb NOT NULL DEFAULT '{}', attempts bigint NOT NULL DEFAULT 0,
    available_at timestamptz NOT NULL, claimed_at timestamptz, lease_until timestamptz, completed_at timestamptz,
    last_error text, created_at timestamptz NOT NULL,
    PRIMARY KEY(scope_id, id), UNIQUE(scope_id, effect_key),
    FOREIGN KEY(scope_id, source, host, external_id) REFERENCES external_refs(scope_id, source, host, external_id)
);
CREATE INDEX task_source_effects_ready ON task_source_effects(scope_id, completed_at, available_at, claimed_at);
DO $$ DECLARE t text; BEGIN
 FOREACH t IN ARRAY ARRAY['project_task_sources','external_refs','task_source_effects'] LOOP
  EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
  EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
  EXECUTE format('CREATE POLICY axl_scope ON %I USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope())', t);
 END LOOP;
END $$;
