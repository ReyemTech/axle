-- A project turns an agent context source (kind 'source', target its owner/repo) or one served
-- skill (kind 'skill', target the skill's name) off for its own sessions. A workspace lock
-- (`source:<repo>` in axle.toml) wins over a disable; that is read, not stored, here.
-- Postgres flavour; kept in step with migrations/sqlite/202612241348_source_disables.sql.
-- Additive only: a new table, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE source_disables (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    project_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('source','skill')),
    target text NOT NULL,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, project_id, kind, target),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
ALTER TABLE source_disables ENABLE ROW LEVEL SECURITY;
ALTER TABLE source_disables FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON source_disables
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
