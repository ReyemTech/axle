-- Agent context, step 16: each machine's answer to "install this expected plugin?"
-- (`service::plugin_asks`, the `plugin_answer` tool). One row per machine, harness, project
-- and plugin; `project_id` is NULL for a source that applies to every project (the answer is
-- per machine). `answer` is `installed`, `later` or `never`; `approved_commit` is the commit
-- it was given at (a later answer asks again at a new one). Additive only: a new table, no
-- rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE plugin_answers (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    host text NOT NULL,
    harness text NOT NULL,
    project_id uuid,
    repo text NOT NULL,
    plugin text NOT NULL,
    answer text NOT NULL,
    approved_commit text NOT NULL,
    answered_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX plugin_answers_machine ON plugin_answers (scope_id, host, harness);
-- One answer per machine, harness, source, plugin and project (none for a machine-wide
-- answer): `put_plugin_answer` upserts on it, so concurrent answers leave one row.
CREATE UNIQUE INDEX plugin_answers_key ON plugin_answers
    (scope_id, host, harness, repo, plugin, COALESCE(project_id, '00000000-0000-0000-0000-000000000000'::uuid));
ALTER TABLE plugin_answers ENABLE ROW LEVEL SECURITY;
ALTER TABLE plugin_answers FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON plugin_answers
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
