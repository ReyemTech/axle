-- no-transaction
-- axl:rebuild SQLite cannot widen a CHECK in place: `project_findings` is rebuilt with every
-- column, index and trigger it has, its kind CHECK widened to `doc`.
--
-- Knowledge: project docs (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md,
-- "Part 2"), SQLite flavour. Kept in step with
-- migrations/postgres/202612200514_project_findings_doc_rebuild.sql.
--
-- `project_findings.kind` gains `doc`: a named, long, versioned Markdown document per project.
-- Create-copy-drop-rename as 202612030541_harness_channels does: foreign keys off (a no-op
-- inside a transaction, so this runs outside sqlx's and opens its own), every column of
-- 202612180430_project_findings copied, both indexes and both scope triggers recreated.
-- `project_finding_events` and the self-reference name the table, so they bind to the
-- rebuilt one; `PRAGMA foreign_key_check` runs before the commit.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

CREATE TABLE project_findings_new (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('fact', 'failed', 'patch_summary', 'suggestion', 'doc')),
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

INSERT INTO project_findings_new
       (scope_id, id, project_id, kind, title, body, evidence, paths, symbol, fold_key, task_id,
        tags, status, superseded_by, pinned, author_agent_id, created_at, updated_at, search,
        embedding, embedding_model, embedding_dim)
SELECT scope_id, id, project_id, kind, title, body, evidence, paths, symbol, fold_key, task_id,
       tags, status, superseded_by, pinned, author_agent_id, created_at, updated_at, search,
       embedding, embedding_model, embedding_dim
  FROM project_findings;

DROP TABLE project_findings;
ALTER TABLE project_findings_new RENAME TO project_findings;

CREATE UNIQUE INDEX project_findings_open_fold
    ON project_findings(scope_id, project_id, kind, fold_key)
    WHERE status = 'open' AND fold_key IS NOT NULL;
CREATE INDEX project_findings_list ON project_findings(scope_id, project_id, updated_at);
CREATE TRIGGER project_findings_scope_required BEFORE INSERT ON project_findings WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_findings_scope_fixed BEFORE UPDATE OF scope_id ON project_findings WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys = ON;
