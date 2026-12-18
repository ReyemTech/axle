-- Findings board, step 1: short typed notes agents post per project, folded instead of
-- duplicated, with an append-only history. SQLite flavour; kept in step with
-- migrations/postgres/202612180430_project_findings.sql.
--
-- `project_findings` holds one row per fold: `fold_key` is the normalised first path, `#`,
-- and the symbol (NULL when either is missing: such notes never fold), and at most one open
-- row per project, kind and fold key exists. `paths` and `tags` are JSON arrays of text.
-- `embedding` is the note's vector as little-endian f32 bytes, written by
-- `set_finding_embedding` and cleared whenever title or body change. `search` is title and
-- body lower-cased in Rust; keyword search scans it (a project holds hundreds of notes, not
-- millions), so no FTS table.
-- `project_finding_events` is the history: one row per change, `previous` the replaced
-- values as JSON. Additive only: new tables, no rows written.
CREATE UNIQUE INDEX IF NOT EXISTS projects_scope_id_id ON projects(scope_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS tasks_scope_id_id ON tasks(scope_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS agents_scope_id_id ON agents(scope_id, id);
CREATE TABLE project_findings (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('fact', 'failed', 'patch_summary', 'suggestion')),
    title TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    evidence TEXT,
    paths TEXT NOT NULL DEFAULT '[]',
    symbol TEXT,
    fold_key TEXT,
    task_id TEXT,
    tags TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL CHECK (status IN ('open', 'superseded', 'resolved', 'archived')),
    superseded_by TEXT,
    pinned INTEGER NOT NULL DEFAULT 0,
    author_agent_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    search TEXT NOT NULL DEFAULT '',
    embedding BLOB,
    embedding_model TEXT,
    embedding_dim INTEGER,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, author_agent_id) REFERENCES agents(scope_id, id),
    FOREIGN KEY (scope_id, superseded_by) REFERENCES project_findings(scope_id, id)
);
CREATE UNIQUE INDEX project_findings_open_fold
    ON project_findings(scope_id, project_id, kind, fold_key)
    WHERE status = 'open' AND fold_key IS NOT NULL;
CREATE INDEX project_findings_list ON project_findings(scope_id, project_id, updated_at);
CREATE TRIGGER project_findings_scope_required BEFORE INSERT ON project_findings WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_findings_scope_fixed BEFORE UPDATE OF scope_id ON project_findings WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TABLE project_finding_events (
    scope_id TEXT NOT NULL DEFAULT '',
    finding_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event TEXT NOT NULL CHECK (event IN ('posted', 'folded', 'superseded', 'resolved',
                                         'pinned', 'unpinned', 'archived')),
    previous TEXT,
    agent_id TEXT,
    at TEXT NOT NULL,
    PRIMARY KEY (scope_id, finding_id, seq),
    FOREIGN KEY (scope_id, finding_id) REFERENCES project_findings(scope_id, id),
    FOREIGN KEY (scope_id, agent_id) REFERENCES agents(scope_id, id)
);
CREATE TRIGGER project_finding_events_scope_required BEFORE INSERT ON project_finding_events WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_finding_events_scope_fixed BEFORE UPDATE OF scope_id ON project_finding_events WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
