-- Fleets phase 2: the run queue and enrolled nodes. Postgres flavour; kept in step with
-- migrations/sqlite/202612211530_fleet.sql (see there for the columns).
--
-- Every new table is scoped with forced row-level security, a scope-first primary key and
-- composite references; the two references to server-level `tokens` stay single-column.
-- New tables reference existing parents and nothing existing references them, so no FORCE
-- lift is needed. Additive only: two columns on tokens, one on enrollments, new tables.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tokens ADD COLUMN kind text NOT NULL DEFAULT 'agent'
    CHECK (kind IN ('agent', 'node', 'run'));
ALTER TABLE tokens ADD COLUMN expires_at timestamptz;
ALTER TABLE enrollments ADD COLUMN purpose text NOT NULL DEFAULT 'agent'
    CHECK (purpose IN ('agent', 'node'));

CREATE TABLE fleet_nodes (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    name text NOT NULL,
    token_id uuid NOT NULL REFERENCES tokens(id),
    status text NOT NULL DEFAULT 'active',
    capacity integer NOT NULL DEFAULT 1,
    labels_json jsonb NOT NULL DEFAULT '[]',
    harnesses_json jsonb NOT NULL DEFAULT '[]',
    permission_profile text NOT NULL DEFAULT 'sandboxed',
    os text,
    arch text,
    version text,
    last_heartbeat_at timestamptz,
    created_at timestamptz NOT NULL,
    removed_at timestamptz,
    PRIMARY KEY (scope_id, id)
);
CREATE UNIQUE INDEX fleet_nodes_name ON fleet_nodes (scope_id, name) WHERE status <> 'removed';
CREATE INDEX fleet_nodes_token ON fleet_nodes (scope_id, token_id);
ALTER TABLE fleet_nodes ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_nodes FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_nodes
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_runs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    task_id uuid NOT NULL,
    project_id uuid NOT NULL,
    node_id uuid,
    node_name text,
    slot integer,
    session_id uuid,
    harness text NOT NULL,
    purpose text NOT NULL,
    status text NOT NULL DEFAULT 'queued',
    outcome text,
    attempt integer NOT NULL DEFAULT 1,
    retry_of uuid,
    requested_by text NOT NULL,
    reason text NOT NULL DEFAULT 'manual',
    max_runtime_minutes integer NOT NULL,
    max_retries integer NOT NULL DEFAULT 0,
    lease_expires_at timestamptz,
    lease_epoch bigint NOT NULL DEFAULT 0,
    deadline_at timestamptz,
    queued_at timestamptz NOT NULL,
    claimed_at timestamptz,
    started_at timestamptz,
    ended_at timestamptz,
    exit_code integer,
    branch text,
    head_sha text,
    summary text,
    error text,
    log_tail text,
    run_token_id uuid REFERENCES tokens(id),
    log_bytes bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id),
    FOREIGN KEY (scope_id, node_id) REFERENCES fleet_nodes(scope_id, id)
        ON DELETE SET NULL (node_id),
    FOREIGN KEY (scope_id, session_id) REFERENCES sessions(scope_id, id)
        ON DELETE SET NULL (session_id),
    FOREIGN KEY (scope_id, retry_of) REFERENCES fleet_runs(scope_id, id)
        ON DELETE SET NULL (retry_of)
);
CREATE UNIQUE INDEX fleet_runs_live_task ON fleet_runs (scope_id, task_id)
    WHERE status IN ('queued', 'claimed', 'preparing', 'running');
CREATE UNIQUE INDEX fleet_runs_live_slot ON fleet_runs (scope_id, node_id, slot)
    WHERE status IN ('claimed', 'preparing', 'running');
CREATE INDEX fleet_runs_queued ON fleet_runs (scope_id, status, queued_at)
    WHERE status = 'queued';
CREATE INDEX fleet_runs_leases ON fleet_runs (scope_id, lease_expires_at)
    WHERE status IN ('claimed', 'preparing', 'running');
-- The session bind in `create_session` looks the run up by its token.
CREATE INDEX fleet_runs_token ON fleet_runs (scope_id, run_token_id)
    WHERE run_token_id IS NOT NULL;
CREATE INDEX fleet_runs_session ON fleet_runs (scope_id, session_id)
    WHERE session_id IS NOT NULL;
CREATE INDEX fleet_runs_task ON fleet_runs (scope_id, task_id, queued_at);
CREATE INDEX fleet_runs_retry_of ON fleet_runs (scope_id, retry_of) WHERE retry_of IS NOT NULL;
CREATE INDEX fleet_runs_node ON fleet_runs (scope_id, node_id) WHERE node_id IS NOT NULL;
ALTER TABLE fleet_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_runs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_runs
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_run_events (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    run_id uuid NOT NULL,
    at timestamptz NOT NULL,
    kind text NOT NULL,
    detail_json jsonb NOT NULL DEFAULT '{}',
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_events_run ON fleet_run_events (scope_id, run_id, at);
ALTER TABLE fleet_run_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_run_events FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_run_events
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_run_logs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    run_id uuid NOT NULL,
    seq bigint NOT NULL,
    at timestamptz NOT NULL,
    stream text NOT NULL,
    text text NOT NULL,
    PRIMARY KEY (scope_id, run_id, seq),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_logs_at ON fleet_run_logs (scope_id, at);
ALTER TABLE fleet_run_logs ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_run_logs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_run_logs
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE fleet_run_github_tokens (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    run_id uuid NOT NULL,
    sealed text NOT NULL,
    key_id text NOT NULL,
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL,
    revoked_at timestamptz,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, run_id) REFERENCES fleet_runs(scope_id, id)
);
CREATE INDEX fleet_run_github_tokens_run ON fleet_run_github_tokens (scope_id, run_id);
CREATE INDEX fleet_run_github_tokens_live ON fleet_run_github_tokens (scope_id, expires_at)
    WHERE revoked_at IS NULL;
ALTER TABLE fleet_run_github_tokens ENABLE ROW LEVEL SECURITY;
ALTER TABLE fleet_run_github_tokens FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON fleet_run_github_tokens
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
