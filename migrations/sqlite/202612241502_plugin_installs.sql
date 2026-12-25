-- Agent context, step 15: which expected plugins each machine has installed. SQLite
-- flavour; kept in step with migrations/postgres/202612241502_plugin_installs.sql (see there
-- for the columns). Additive only: a new table, no rows written.
CREATE TABLE plugin_installs (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT NOT NULL,
    host TEXT NOT NULL,
    harness TEXT NOT NULL,
    project_id TEXT,
    repo TEXT NOT NULL,
    plugin TEXT NOT NULL DEFAULT '',
    installed INTEGER NOT NULL,
    install_scope TEXT,
    version TEXT,
    git_commit_sha TEXT,
    reported_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX plugin_installs_machine ON plugin_installs(scope_id, host, harness);
CREATE TRIGGER plugin_installs_scope_required BEFORE INSERT ON plugin_installs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER plugin_installs_scope_fixed BEFORE UPDATE OF scope_id ON plugin_installs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
