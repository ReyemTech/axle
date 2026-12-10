-- The delivery engine skeleton (step 1), Postgres flavour. Kept in step with
-- migrations/sqlite/202612092000_delivery_engine.sql.
--
-- `engine_work`: the engine's queue, one row per (forge, host, repo, number) (number 0 is the
-- repo), claimed under a lease. `pr_snapshots`: the last observed state of a PR.
-- `engine_marks`: per-head rule marks. `engine_actions`: the operational log of what the rules
-- decided, one row per (PR, head, rule, decision).
--
-- All four tables are scoped: `scope_id` defaults to the bound scope, row-level security is
-- enabled and forced under the `axl_scope` policy. None references another scoped table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE engine_work (
    scope_id         uuid NOT NULL DEFAULT axl_current_scope(),
    id               uuid PRIMARY KEY,
    forge            text NOT NULL,
    host             text NOT NULL,
    repo_path        text NOT NULL,
    number           bigint NOT NULL,
    reason           text NOT NULL CHECK (reason IN ('reconcile', 'nudge')),
    state            text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'leased')),
    not_before       timestamptz NOT NULL,
    lease_token      uuid,
    lease_until      timestamptz,
    attempts         integer NOT NULL DEFAULT 0,
    requeue          boolean NOT NULL DEFAULT false,
    last_error       text,
    last_error_class text,
    created_at       timestamptz NOT NULL,
    updated_at       timestamptz NOT NULL,
    UNIQUE (scope_id, forge, host, repo_path, number)
);
CREATE INDEX engine_work_claim ON engine_work (scope_id, state, not_before);

CREATE TABLE pr_snapshots (
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    forge       text NOT NULL,
    host        text NOT NULL,
    repo_path   text NOT NULL,
    number      bigint NOT NULL,
    head_sha    text NOT NULL,
    base_sha    text NOT NULL,
    state       text NOT NULL CHECK (state IN ('open', 'merged', 'closed')),
    draft       boolean NOT NULL,
    ci          text NOT NULL CHECK (ci IN ('passing', 'pending', 'failing', 'none')),
    merge_state text NOT NULL
                CHECK (merge_state IN ('clean', 'behind', 'conflict', 'blocked', 'unstable', 'unknown')),
    patch_hash  text,
    snapshot    jsonb NOT NULL,
    credential  text NOT NULL,
    taken_at    timestamptz NOT NULL,
    PRIMARY KEY (scope_id, forge, host, repo_path, number)
);
CREATE INDEX pr_snapshots_taken ON pr_snapshots (scope_id, taken_at);

CREATE TABLE engine_marks (
    scope_id   uuid NOT NULL DEFAULT axl_current_scope(),
    id         uuid PRIMARY KEY,
    forge      text NOT NULL,
    host       text NOT NULL,
    repo_path  text NOT NULL,
    number     bigint NOT NULL,
    head_sha   text NOT NULL,
    rule       text NOT NULL,
    detail     jsonb NOT NULL,
    created_at timestamptz NOT NULL,
    UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)
);

CREATE TABLE engine_actions (
    scope_id        uuid NOT NULL DEFAULT axl_current_scope(),
    id              uuid PRIMARY KEY,
    forge           text NOT NULL,
    host            text NOT NULL,
    repo_path       text NOT NULL,
    number          bigint NOT NULL,
    head_sha        text NOT NULL,
    rule            text NOT NULL,
    decision        text NOT NULL CHECK (decision IN ('action', 'skip')),
    action_kind     text,
    idempotency_key text,
    reason          text NOT NULL,
    mode            text NOT NULL CHECK (mode IN ('shadow', 'live')),
    outcome         text NOT NULL CHECK (outcome IN ('pending', 'done', 'failed', 'skipped')),
    error_class     text,
    detail          jsonb NOT NULL,
    first_seen_at   timestamptz NOT NULL,
    last_seen_at    timestamptz NOT NULL,
    seen_count      integer NOT NULL DEFAULT 1,
    finished_at     timestamptz
);
CREATE INDEX engine_actions_pr
    ON engine_actions (scope_id, forge, host, repo_path, number, rule, last_seen_at);
CREATE INDEX engine_actions_seen ON engine_actions (scope_id, last_seen_at);

ALTER TABLE engine_work ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_work FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_work
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE pr_snapshots ENABLE ROW LEVEL SECURITY;
ALTER TABLE pr_snapshots FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON pr_snapshots
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE engine_marks ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_marks FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_marks
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE engine_actions ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_actions FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_actions
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
