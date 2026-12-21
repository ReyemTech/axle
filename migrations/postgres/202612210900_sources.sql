CREATE TABLE sources (
    scope_id text NOT NULL DEFAULT current_setting('axl.scope_id'),
    id text NOT NULL,
    repo text NOT NULL,
    path text NOT NULL DEFAULT '',
    ref text NOT NULL,
    rev text NOT NULL,
    policy text NOT NULL CHECK (policy IN ('pin','review','auto')),
    mode text NOT NULL CHECK (mode IN ('auto','serve','install')),
    applies_to jsonb NOT NULL,
    audience jsonb NOT NULL DEFAULT '[]'::jsonb,
    live_commit text,
    seen_commit text,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id),
    UNIQUE (scope_id, repo)
);
CREATE INDEX sources_scope_repo ON sources(scope_id, repo);
ALTER TABLE sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE sources FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON sources USING (scope_id = current_setting('axl.scope_id', true)) WITH CHECK (scope_id = current_setting('axl.scope_id', true));
