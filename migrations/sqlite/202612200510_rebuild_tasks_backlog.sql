-- no-transaction
-- axl:rebuild widens the `tasks.status` CHECK with `backlog`; SQLite cannot change a CHECK in place, so the table is rebuilt keeping every column, index and trigger.
-- The task backlog (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md), SQLite
-- flavour. Kept in step with migrations/postgres/202612200510_rebuild_tasks_backlog.sql.
--
-- The documented create-copy-drop-rename procedure, as 0012_delivery did. Foreign keys must
-- be off while the old table is dropped, and `PRAGMA foreign_keys` is a no-op inside a
-- transaction, so this migration runs outside sqlx's transaction and opens its own. The new
-- table is a pure copy: every column added since 0012 (`auto_parent`, `priority`,
-- `scope_id`, `waiting_until`, the push columns, `rank`, `size`, `requirements_json`,
-- `standing_job_id`), every index and both scope triggers. References to `tasks(id)` name
-- the table, so they follow the rename. The new columns of the backlog come in the next,
-- additive migration.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

CREATE TABLE tasks_new (
    id                     TEXT PRIMARY KEY,
    project_id             TEXT NOT NULL REFERENCES projects(id),
    parent_id              TEXT REFERENCES tasks(id),
    title                  TEXT NOT NULL,
    body                   TEXT NOT NULL DEFAULT '',
    status                 TEXT NOT NULL DEFAULT 'open'
                           CHECK (status IN ('requested', 'backlog', 'open', 'planning',
                                             'claimed', 'blocked', 'review', 'delivering',
                                             'done', 'cancelled')),
    owner_session_id       TEXT REFERENCES sessions(id),
    owner_agent_id         TEXT REFERENCES agents(id),
    lease_expires_at       TEXT,
    lease_ttl_secs         INTEGER,
    lease_epoch            INTEGER NOT NULL DEFAULT 0,
    eligible_harness       TEXT,
    eligible_host          TEXT,
    created_by_agent_id    TEXT REFERENCES agents(id),
    created_by_session_id  TEXT REFERENCES sessions(id),
    token_id               TEXT REFERENCES tokens(id),
    created_at             TEXT NOT NULL,
    updated_at             TEXT NOT NULL,
    version                INTEGER NOT NULL DEFAULT 0,
    requires_plan          INTEGER NOT NULL DEFAULT 0 CHECK (requires_plan IN (0, 1)),
    plan_state             TEXT NOT NULL DEFAULT 'none'
                           CHECK (plan_state IN ('none', 'drafting', 'submitted',
                                                 'changes_requested', 'approved')),
    done_at                TEXT,
    acked_at               TEXT,
    block_reason           TEXT,
    blocked_at             TEXT,
    waiting_kind           TEXT
                           CHECK (waiting_kind IS NULL
                                  OR waiting_kind IN ('human', 'task', 'external')),
    waiting_task_id        TEXT REFERENCES tasks(id),
    waiting_text           TEXT,
    unblock_text           TEXT,
    sanctioned             INTEGER NOT NULL DEFAULT 0 CHECK (sanctioned IN (0, 1)),
    request_depth          INTEGER NOT NULL DEFAULT 0,
    origin_task_id         TEXT REFERENCES tasks(id),
    request_chain          TEXT NOT NULL DEFAULT '[]',
    request_dedupe_key     TEXT,
    delivery_stage         TEXT
                           CHECK (delivery_stage IN ('in_pr', 'merged', 'released', 'deployed')),
    auto_parent            INTEGER NOT NULL DEFAULT 0 CHECK (auto_parent IN (0, 1)),
    priority               TEXT NOT NULL DEFAULT 'normal'
                           CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    scope_id               TEXT NOT NULL DEFAULT '',
    waiting_until          TEXT
                           CHECK (waiting_until IS NULL
                                  OR waiting_until IN ('merged', 'released', 'deployed', 'done')),
    pushed_branch          TEXT,
    pushed_head            TEXT,
    pushed_unpushed        INTEGER CHECK (pushed_unpushed IN (0, 1)),
    pushed_session         TEXT,
    pushed_at              TEXT,
    pushed_moved_at        TEXT,
    rank                   TEXT,
    size                   TEXT NOT NULL DEFAULT 'M' CHECK (size IN ('XS','S','M','L','XL')),
    requirements_json      TEXT NOT NULL DEFAULT '[]',
    standing_job_id        TEXT REFERENCES standing_jobs(id) ON DELETE SET NULL
);

INSERT INTO tasks_new
    (id, project_id, parent_id, title, body, status, owner_session_id, owner_agent_id,
     lease_expires_at, lease_ttl_secs, lease_epoch, eligible_harness, eligible_host,
     created_by_agent_id, created_by_session_id, token_id, created_at, updated_at, version,
     requires_plan, plan_state, done_at, acked_at, block_reason, blocked_at, waiting_kind,
     waiting_task_id, waiting_text, unblock_text, sanctioned, request_depth, origin_task_id,
     request_chain, request_dedupe_key, delivery_stage, auto_parent, priority, scope_id,
     waiting_until, pushed_branch, pushed_head, pushed_unpushed, pushed_session, pushed_at,
     pushed_moved_at, rank, size, requirements_json, standing_job_id)
SELECT id, project_id, parent_id, title, body, status, owner_session_id, owner_agent_id,
       lease_expires_at, lease_ttl_secs, lease_epoch, eligible_harness, eligible_host,
       created_by_agent_id, created_by_session_id, token_id, created_at, updated_at, version,
       requires_plan, plan_state, done_at, acked_at, block_reason, blocked_at, waiting_kind,
       waiting_task_id, waiting_text, unblock_text, sanctioned, request_depth, origin_task_id,
       request_chain, request_dedupe_key, delivery_stage, auto_parent, priority, scope_id,
       waiting_until, pushed_branch, pushed_head, pushed_unpushed, pushed_session, pushed_at,
       pushed_moved_at, rank, size, requirements_json, standing_job_id
  FROM tasks;

DROP TABLE tasks;
ALTER TABLE tasks_new RENAME TO tasks;

CREATE INDEX tasks_project_status ON tasks (project_id, status, created_at);
CREATE INDEX tasks_parent ON tasks (parent_id);
CREATE INDEX tasks_owner_session ON tasks (owner_session_id);
CREATE INDEX tasks_waiting_task ON tasks (waiting_task_id) WHERE waiting_task_id IS NOT NULL;
CREATE INDEX tasks_delivery ON tasks (project_id, status, delivery_stage);
CREATE INDEX tasks_done ON tasks (scope_id, done_at, id) WHERE status = 'done';
CREATE INDEX tasks_request_dedupe ON tasks (scope_id, request_dedupe_key, created_at);
CREATE INDEX tasks_scope_status ON tasks (scope_id, status, created_at);
CREATE UNIQUE INDEX tasks_scope_id_id ON tasks (scope_id, id);
CREATE INDEX project_activity_tasks_created ON tasks (scope_id, project_id, created_at);
CREATE INDEX project_activity_tasks_updated ON tasks (scope_id, project_id, updated_at);
CREATE INDEX tasks_standing_job ON tasks (standing_job_id) WHERE standing_job_id IS NOT NULL;

CREATE TRIGGER tasks_scope_required BEFORE INSERT ON tasks WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER tasks_scope_fixed BEFORE UPDATE OF scope_id ON tasks WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys = ON;
