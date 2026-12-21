-- Fleets phase 2 (docs/superpowers/plans/2026-12-21-fleets-2-run-queue-and-node.md §2): the
-- run queue and enrolled nodes. SQLite flavour; kept in step with
-- migrations/postgres/202612211530_fleet.sql.
--
-- Tokens gain a kind (`agent`, `node`, `run`) and an optional expiry; enrollments a purpose
-- (`agent` or `node`). Five scoped tables: nodes, runs, run events (append-only), run logs
-- (capped per run, pruned by age) and sealed per-run GitHub tokens. `reason`, `purpose`,
-- `status` and `outcome` are plain text without CHECK, so later phases add values without a
-- rebuild. Additive only: two columns on tokens, one on enrollments, new tables, no rows.
ALTER TABLE tokens ADD COLUMN kind TEXT NOT NULL DEFAULT 'agent'
    CHECK (kind IN ('agent', 'node', 'run'));
ALTER TABLE tokens ADD COLUMN expires_at TEXT;
ALTER TABLE enrollments ADD COLUMN purpose TEXT NOT NULL DEFAULT 'agent'
    CHECK (purpose IN ('agent', 'node'));

CREATE TABLE fleet_nodes (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    token_id TEXT NOT NULL REFERENCES tokens(id),
    status TEXT NOT NULL DEFAULT 'active',
    capacity INTEGER NOT NULL DEFAULT 1,
    labels_json TEXT NOT NULL DEFAULT '[]',
    harnesses_json TEXT NOT NULL DEFAULT '[]',
    permission_profile TEXT NOT NULL DEFAULT 'sandboxed',
    os TEXT,
    arch TEXT,
    version TEXT,
    last_heartbeat_at TEXT,
    created_at TEXT NOT NULL,
    removed_at TEXT
);
CREATE UNIQUE INDEX fleet_nodes_scope_id_id ON fleet_nodes(scope_id, id);
CREATE UNIQUE INDEX fleet_nodes_name ON fleet_nodes(scope_id, name) WHERE status <> 'removed';
CREATE INDEX fleet_nodes_token ON fleet_nodes(token_id);
CREATE TRIGGER fleet_nodes_scope_required BEFORE INSERT ON fleet_nodes WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_nodes_scope_fixed BEFORE UPDATE OF scope_id ON fleet_nodes WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_runs (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    node_id TEXT,
    node_name TEXT,
    slot INTEGER,
    -- No foreign key here: SQLite's `sessions` has no `(scope_id, id)` key to name, and the
    -- session prune keeps a session a run names (`empty_session!`).
    session_id TEXT,
    harness TEXT NOT NULL,
    purpose TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'queued',
    outcome TEXT,
    attempt INTEGER NOT NULL DEFAULT 1,
    retry_of TEXT,
    requested_by TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT 'manual',
    max_runtime_minutes INTEGER NOT NULL,
    max_retries INTEGER NOT NULL DEFAULT 0,
    lease_expires_at TEXT,
    lease_epoch INTEGER NOT NULL DEFAULT 0,
    deadline_at TEXT,
    queued_at TEXT NOT NULL,
    claimed_at TEXT,
    started_at TEXT,
    ended_at TEXT,
    exit_code INTEGER,
    branch TEXT,
    head_sha TEXT,
    summary TEXT,
    error TEXT,
    log_tail TEXT,
    run_token_id TEXT REFERENCES tokens(id),
    log_bytes INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id),
    FOREIGN KEY (scope_id, retry_of) REFERENCES fleet_runs(scope_id, id)
);
CREATE UNIQUE INDEX fleet_runs_scope_id_id ON fleet_runs(scope_id, id);
-- One live run per task, and one live run per node slot.
CREATE UNIQUE INDEX fleet_runs_live_task ON fleet_runs(scope_id, task_id)
    WHERE status IN ('queued', 'claimed', 'preparing', 'running');
CREATE UNIQUE INDEX fleet_runs_live_slot ON fleet_runs(scope_id, node_id, slot)
    WHERE status IN ('claimed', 'preparing', 'running');
CREATE INDEX fleet_runs_queued ON fleet_runs(scope_id, status, queued_at)
    WHERE status = 'queued';
CREATE INDEX fleet_runs_leases ON fleet_runs(scope_id, lease_expires_at)
    WHERE status IN ('claimed', 'preparing', 'running');
-- The session bind in `create_session` looks the run up by its token.
CREATE INDEX fleet_runs_token ON fleet_runs(run_token_id) WHERE run_token_id IS NOT NULL;
CREATE INDEX fleet_runs_session ON fleet_runs(session_id) WHERE session_id IS NOT NULL;
CREATE INDEX fleet_runs_task ON fleet_runs(scope_id, task_id, queued_at);
CREATE TRIGGER fleet_runs_scope_required BEFORE INSERT ON fleet_runs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_runs_scope_fixed BEFORE UPDATE OF scope_id ON fleet_runs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_run_events (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    at TEXT NOT NULL,
    kind TEXT NOT NULL,
    detail_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_events_run ON fleet_run_events(scope_id, run_id, at);
CREATE TRIGGER fleet_run_events_scope_required BEFORE INSERT ON fleet_run_events WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_run_events_scope_fixed BEFORE UPDATE OF scope_id ON fleet_run_events WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_run_logs (
    scope_id TEXT NOT NULL DEFAULT '',
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    at TEXT NOT NULL,
    stream TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (scope_id, run_id, seq),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_logs_at ON fleet_run_logs(scope_id, at);
CREATE TRIGGER fleet_run_logs_scope_required BEFORE INSERT ON fleet_run_logs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_run_logs_scope_fixed BEFORE UPDATE OF scope_id ON fleet_run_logs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE fleet_run_github_tokens (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    sealed TEXT NOT NULL,
    key_id TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    revoked_at TEXT,
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_github_tokens_run ON fleet_run_github_tokens(scope_id, run_id);
CREATE INDEX fleet_run_github_tokens_live ON fleet_run_github_tokens(scope_id, expires_at)
    WHERE revoked_at IS NULL;
CREATE TRIGGER fleet_run_github_tokens_scope_required BEFORE INSERT ON fleet_run_github_tokens WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER fleet_run_github_tokens_scope_fixed BEFORE UPDATE OF scope_id ON fleet_run_github_tokens WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
