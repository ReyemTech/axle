-- Agent context, step 15: which expected plugins each machine has installed, as its
-- SessionStart hook reports them (`service::plugin_installs`). One row per machine, harness,
-- expected source and plugin; `project_id` is NULL for an install at the harness's user
-- scope (every project on the machine). `plugin` is '' on the row that says an expected
-- source has nothing installed. A report replaces the machine's rows for its project and its
-- global rows. Additive only: a new table, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE plugin_installs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    host text NOT NULL,
    harness text NOT NULL,
    project_id uuid,
    repo text NOT NULL,
    plugin text NOT NULL DEFAULT '',
    installed boolean NOT NULL,
    install_scope text,
    version text,
    git_commit_sha text,
    reported_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX plugin_installs_machine ON plugin_installs (scope_id, host, harness);
ALTER TABLE plugin_installs ENABLE ROW LEVEL SECURITY;
ALTER TABLE plugin_installs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON plugin_installs
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
