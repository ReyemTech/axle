-- Agent context: which skills each session was served, at which commit and digest (Skills
-- spec §12; `skill_get`, the MCP Skills extension's `skills/get` and `resources/read`). One
-- row per session, source, skill and commit, written once when first served. No foreign key
-- to sessions: the session prune deletes a session's rows with it. Additive only: a new
-- table, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE session_skills (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    session_id uuid NOT NULL,
    source text NOT NULL,
    name text NOT NULL,
    commit_sha text NOT NULL,
    digest text NOT NULL,
    served_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, session_id, source, name, commit_sha)
);
ALTER TABLE session_skills ENABLE ROW LEVEL SECURITY;
ALTER TABLE session_skills FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON session_skills
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
