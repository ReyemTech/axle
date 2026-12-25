-- A project turns an agent context source (kind 'source', target its owner/repo) or one served
-- skill (kind 'skill', target the skill's name) off for its own sessions. A workspace lock
-- (`source:<repo>` in axle.toml) wins over a disable; that is read, not stored, here.
-- SQLite flavour; kept in step with migrations/postgres/202612241348_source_disables.sql.
-- Additive only: a new table, no rows written.
CREATE TABLE source_disables (
    scope_id TEXT NOT NULL DEFAULT '',
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('source','skill')),
    target TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, project_id, kind, target),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE TRIGGER source_disables_scope_required BEFORE INSERT ON source_disables WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER source_disables_scope_fixed BEFORE UPDATE OF scope_id ON source_disables WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
