-- Neutral task source bindings, idempotency references and retryable outbound effects.
CREATE UNIQUE INDEX IF NOT EXISTS projects_scope_id_id ON projects(scope_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS tasks_scope_id_id ON tasks(scope_id, id);
CREATE TABLE project_task_sources (
    scope_id TEXT NOT NULL DEFAULT '', project_id TEXT NOT NULL,
    source TEXT NOT NULL, host TEXT NOT NULL, external_project_id TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)), trigger TEXT NOT NULL,
    config_json TEXT NOT NULL DEFAULT '{}', updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, project_id, source, host),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE INDEX project_task_sources_scope ON project_task_sources(scope_id, source, host);
CREATE TABLE external_refs (
    scope_id TEXT NOT NULL DEFAULT '', source TEXT NOT NULL, host TEXT NOT NULL,
    external_id TEXT NOT NULL, task_id TEXT NOT NULL,
    project_id TEXT NOT NULL, canonical_url TEXT NOT NULL,
    metadata_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, source, host, external_id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE INDEX external_refs_task ON external_refs(scope_id, task_id);
CREATE TABLE task_source_effects (
    scope_id TEXT NOT NULL DEFAULT '', id TEXT NOT NULL, source TEXT NOT NULL, host TEXT NOT NULL,
    external_id TEXT NOT NULL, effect_key TEXT NOT NULL, kind TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}', attempts INTEGER NOT NULL DEFAULT 0,
    available_at TEXT NOT NULL, claimed_at TEXT, lease_until TEXT, completed_at TEXT, last_error TEXT,
    created_at TEXT NOT NULL, PRIMARY KEY(scope_id, id), UNIQUE(scope_id, effect_key),
    FOREIGN KEY (scope_id, source, host, external_id) REFERENCES external_refs(scope_id, source, host, external_id)
);
CREATE INDEX task_source_effects_ready ON task_source_effects(scope_id, completed_at, available_at, claimed_at);
CREATE TRIGGER project_task_sources_scope_required BEFORE INSERT ON project_task_sources WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_task_sources_scope_fixed BEFORE UPDATE OF scope_id ON project_task_sources WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER external_refs_scope_required BEFORE INSERT ON external_refs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER external_refs_scope_fixed BEFORE UPDATE OF scope_id ON external_refs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER task_source_effects_scope_required BEFORE INSERT ON task_source_effects WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_source_effects_scope_fixed BEFORE UPDATE OF scope_id ON task_source_effects WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
