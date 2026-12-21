CREATE TABLE sources (
    scope_id TEXT NOT NULL,
    id TEXT NOT NULL,
    repo TEXT NOT NULL,
    path TEXT NOT NULL DEFAULT '',
    ref TEXT NOT NULL,
    rev TEXT NOT NULL,
    policy TEXT NOT NULL CHECK (policy IN ('pin','review','auto')),
    mode TEXT NOT NULL CHECK (mode IN ('auto','serve','install')),
    applies_to TEXT NOT NULL,
    audience TEXT NOT NULL DEFAULT '[]',
    live_commit TEXT,
    seen_commit TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id),
    UNIQUE (scope_id, repo)
);
CREATE INDEX sources_scope_repo ON sources(scope_id, repo);
CREATE TRIGGER sources_scope_required BEFORE INSERT ON sources WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER sources_scope_fixed BEFORE UPDATE OF scope_id ON sources WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
