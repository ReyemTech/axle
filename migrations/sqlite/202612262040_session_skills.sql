-- Agent context: which skills each session was served. SQLite flavour; kept in step with
-- migrations/postgres/202612262040_session_skills.sql (see there for the columns). Additive
-- only: a new table, no rows written.
CREATE TABLE session_skills (
    scope_id TEXT NOT NULL DEFAULT '',
    session_id TEXT NOT NULL,
    source TEXT NOT NULL,
    name TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    digest TEXT NOT NULL,
    served_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, session_id, source, name, commit_sha)
);
CREATE TRIGGER session_skills_scope_required BEFORE INSERT ON session_skills WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER session_skills_scope_fixed BEFORE UPDATE OF scope_id ON session_skills WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
