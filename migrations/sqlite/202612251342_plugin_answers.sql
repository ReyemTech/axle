-- Agent context, step 16: each machine's answer to "install this expected plugin?". SQLite
-- flavour; kept in step with migrations/postgres/202612251342_plugin_answers.sql (see there
-- for the columns). Additive only: a new table, no rows written.
CREATE TABLE plugin_answers (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    host TEXT NOT NULL,
    harness TEXT NOT NULL,
    project_id TEXT,
    repo TEXT NOT NULL,
    plugin TEXT NOT NULL,
    answer TEXT NOT NULL,
    approved_commit TEXT NOT NULL,
    answered_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX plugin_answers_machine ON plugin_answers(scope_id, host, harness);
CREATE UNIQUE INDEX plugin_answers_key ON plugin_answers
    (scope_id, host, harness, repo, plugin, COALESCE(project_id, ''));
CREATE TRIGGER plugin_answers_scope_required BEFORE INSERT ON plugin_answers WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER plugin_answers_scope_fixed BEFORE UPDATE OF scope_id ON plugin_answers WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
