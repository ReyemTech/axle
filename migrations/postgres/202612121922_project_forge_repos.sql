-- GitHub App projects, phase 1 (docs/superpowers/specs/2026-12-12-github-app-projects-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202612121922_project_forge_repos.sql.
--
-- `project_forge_repos`: one row per repository an App installation (forge, host,
-- `account_external_id`) can see, linked to the project of the repository's key. `repo_id` is
-- the forge's numeric repository id, which survives a rename or transfer; `full_name` is its
-- `owner/name` when last seen. A repository the installation no longer lists is never
-- deleted: a complete sync sets `visible = false` and `gone_at`; seen again, it is visible
-- again. `archived_upstream`: the repository is archived on the forge.
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy, and the project reference is composite.
--
-- `projects.hidden_at`: the human hid the project from the default project lists.

SET LOCAL lock_timeout = '5s';

CREATE TABLE project_forge_repos (
    scope_id             uuid NOT NULL DEFAULT axl_current_scope(),
    project_id           uuid NOT NULL,
    forge                text NOT NULL,
    host                 text NOT NULL,
    account_external_id  text NOT NULL,
    repo_id              bigint NOT NULL,
    full_name            text NOT NULL,
    visible              boolean NOT NULL DEFAULT true,
    archived_upstream    boolean NOT NULL DEFAULT false,
    first_seen_at        timestamptz NOT NULL,
    last_seen_at         timestamptz NOT NULL,
    gone_at              timestamptz,
    PRIMARY KEY (scope_id, forge, host, account_external_id, repo_id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE INDEX project_forge_repos_project ON project_forge_repos (scope_id, project_id);
-- A repository's links under any account, for sync's rename and transfer fallback.
CREATE INDEX project_forge_repos_repo
    ON project_forge_repos (scope_id, forge, host, repo_id, last_seen_at);

ALTER TABLE project_forge_repos ENABLE ROW LEVEL SECURITY;
ALTER TABLE project_forge_repos FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON project_forge_repos
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE projects ADD COLUMN hidden_at timestamptz;
