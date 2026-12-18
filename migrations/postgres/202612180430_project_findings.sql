-- Findings board, step 1: short typed notes agents post per project, folded instead of
-- duplicated, with an append-only history. Postgres flavour; kept in step with
-- migrations/sqlite/202612180430_project_findings.sql (see there for the columns).
--
-- `embedding` is the note's vector as little-endian f32 bytes (bytea, as SQLite's BLOB, so
-- both backends bind the same value). Keyword search scans `search` (title and body lower-cased
-- in Rust) in both backends, so no tsvector. Additive only: new tables, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE project_findings (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    project_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('fact', 'failed', 'patch_summary', 'suggestion')),
    title text NOT NULL,
    body text NOT NULL DEFAULT '',
    evidence text,
    paths jsonb NOT NULL DEFAULT '[]',
    symbol text,
    fold_key text,
    task_id uuid,
    tags jsonb NOT NULL DEFAULT '[]',
    status text NOT NULL CHECK (status IN ('open', 'superseded', 'resolved', 'archived')),
    superseded_by uuid,
    pinned boolean NOT NULL DEFAULT false,
    author_agent_id uuid,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    search text NOT NULL DEFAULT '',
    embedding bytea,
    embedding_model text,
    embedding_dim integer,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, author_agent_id) REFERENCES agents(scope_id, id),
    FOREIGN KEY (scope_id, superseded_by) REFERENCES project_findings(scope_id, id)
);
CREATE UNIQUE INDEX project_findings_open_fold
    ON project_findings (scope_id, project_id, kind, fold_key)
    WHERE status = 'open' AND fold_key IS NOT NULL;
CREATE INDEX project_findings_list ON project_findings (scope_id, project_id, updated_at);
ALTER TABLE project_findings ENABLE ROW LEVEL SECURITY;
ALTER TABLE project_findings FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON project_findings
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
CREATE TABLE project_finding_events (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    finding_id uuid NOT NULL,
    seq integer NOT NULL,
    event text NOT NULL CHECK (event IN ('posted', 'folded', 'superseded', 'resolved',
                                         'pinned', 'unpinned', 'archived')),
    previous jsonb,
    agent_id uuid,
    at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, finding_id, seq),
    FOREIGN KEY (scope_id, finding_id) REFERENCES project_findings(scope_id, id),
    FOREIGN KEY (scope_id, agent_id) REFERENCES agents(scope_id, id)
);
ALTER TABLE project_finding_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE project_finding_events FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON project_finding_events
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
