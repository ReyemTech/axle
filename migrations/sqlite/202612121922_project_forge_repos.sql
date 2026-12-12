-- GitHub App projects, phase 1 (docs/superpowers/specs/2026-12-12-github-app-projects-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202612121922_project_forge_repos.sql.
--
-- `project_forge_repos`: one row per repository an App installation (forge, host,
-- `account_external_id`) can see, linked to the project of the repository's key. `repo_id` is
-- the forge's numeric repository id, which survives a rename or transfer; `full_name` is its
-- `owner/name` when last seen. A repository the installation no longer lists is never
-- deleted: a complete sync sets `visible = 0` and `gone_at`; seen again, it is visible again.
-- `archived_upstream`: the repository is archived on the forge.
--
-- `projects.hidden_at`: the human hid the project from the default project lists.

CREATE TABLE project_forge_repos (
    scope_id             TEXT NOT NULL DEFAULT '',
    project_id           TEXT NOT NULL REFERENCES projects(id),
    forge                TEXT NOT NULL,
    host                 TEXT NOT NULL,
    account_external_id  TEXT NOT NULL,
    repo_id              INTEGER NOT NULL,
    full_name            TEXT NOT NULL,
    visible              INTEGER NOT NULL DEFAULT 1 CHECK (visible IN (0, 1)),
    archived_upstream    INTEGER NOT NULL DEFAULT 0 CHECK (archived_upstream IN (0, 1)),
    first_seen_at        TEXT NOT NULL,
    last_seen_at         TEXT NOT NULL,
    gone_at              TEXT,
    PRIMARY KEY (scope_id, forge, host, account_external_id, repo_id)
);
CREATE INDEX project_forge_repos_project ON project_forge_repos (scope_id, project_id);
-- A repository's links under any account, for sync's rename and transfer fallback.
CREATE INDEX project_forge_repos_repo
    ON project_forge_repos (scope_id, forge, host, repo_id, last_seen_at);

CREATE TRIGGER project_forge_repos_scope_required BEFORE INSERT ON project_forge_repos
WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER project_forge_repos_scope_fixed BEFORE UPDATE OF scope_id ON project_forge_repos
WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

ALTER TABLE projects ADD COLUMN hidden_at TEXT;
