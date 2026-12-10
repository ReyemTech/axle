-- The delivery engine skeleton (step 1), SQLite flavour. Kept in step with
-- migrations/postgres/202612092000_delivery_engine.sql.
--
-- `engine_work`: the engine's queue, one row per (forge, host, repo, number) (number 0 is the
-- repo), claimed under a lease. `pr_snapshots`: the last observed state of a PR.
-- `engine_marks`: per-head rule marks. `engine_actions`: the operational log of what the rules
-- decided, one row per (PR, head, rule, decision).

CREATE TABLE engine_work (
    scope_id         TEXT NOT NULL DEFAULT '',
    id               TEXT PRIMARY KEY,
    forge            TEXT NOT NULL,
    host             TEXT NOT NULL,
    repo_path        TEXT NOT NULL,
    number           INTEGER NOT NULL,
    reason           TEXT NOT NULL CHECK (reason IN ('reconcile', 'nudge')),
    state            TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'leased')),
    not_before       TEXT NOT NULL,
    lease_token      TEXT,
    lease_until      TEXT,
    attempts         INTEGER NOT NULL DEFAULT 0,
    requeue          INTEGER NOT NULL DEFAULT 0 CHECK (requeue IN (0, 1)),
    last_error       TEXT,
    last_error_class TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    UNIQUE (scope_id, forge, host, repo_path, number)
);
CREATE INDEX engine_work_claim ON engine_work (scope_id, state, not_before);

CREATE TABLE pr_snapshots (
    scope_id    TEXT NOT NULL DEFAULT '',
    forge       TEXT NOT NULL,
    host        TEXT NOT NULL,
    repo_path   TEXT NOT NULL,
    number      INTEGER NOT NULL,
    head_sha    TEXT NOT NULL,
    base_sha    TEXT NOT NULL,
    state       TEXT NOT NULL CHECK (state IN ('open', 'merged', 'closed')),
    draft       INTEGER NOT NULL CHECK (draft IN (0, 1)),
    ci          TEXT NOT NULL CHECK (ci IN ('passing', 'pending', 'failing', 'none')),
    merge_state TEXT NOT NULL
                CHECK (merge_state IN ('clean', 'behind', 'conflict', 'blocked', 'unstable', 'unknown')),
    patch_hash  TEXT,
    snapshot    TEXT NOT NULL CHECK (json_valid(snapshot)),
    credential  TEXT NOT NULL,
    taken_at    TEXT NOT NULL,
    PRIMARY KEY (scope_id, forge, host, repo_path, number)
);
CREATE INDEX pr_snapshots_taken ON pr_snapshots (scope_id, taken_at);

CREATE TABLE engine_marks (
    scope_id   TEXT NOT NULL DEFAULT '',
    id         TEXT PRIMARY KEY,
    forge      TEXT NOT NULL,
    host       TEXT NOT NULL,
    repo_path  TEXT NOT NULL,
    number     INTEGER NOT NULL,
    head_sha   TEXT NOT NULL,
    rule       TEXT NOT NULL,
    detail     TEXT NOT NULL CHECK (json_valid(detail)),
    created_at TEXT NOT NULL,
    UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)
);

CREATE TABLE engine_actions (
    scope_id        TEXT NOT NULL DEFAULT '',
    id              TEXT PRIMARY KEY,
    forge           TEXT NOT NULL,
    host            TEXT NOT NULL,
    repo_path       TEXT NOT NULL,
    number          INTEGER NOT NULL,
    head_sha        TEXT NOT NULL,
    rule            TEXT NOT NULL,
    decision        TEXT NOT NULL CHECK (decision IN ('action', 'skip')),
    action_kind     TEXT,
    idempotency_key TEXT,
    reason          TEXT NOT NULL,
    mode            TEXT NOT NULL CHECK (mode IN ('shadow', 'live')),
    outcome         TEXT NOT NULL CHECK (outcome IN ('pending', 'done', 'failed', 'skipped')),
    error_class     TEXT,
    detail          TEXT NOT NULL CHECK (json_valid(detail)),
    first_seen_at   TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    seen_count      INTEGER NOT NULL DEFAULT 1,
    finished_at     TEXT
);
CREATE INDEX engine_actions_pr
    ON engine_actions (scope_id, forge, host, repo_path, number, rule, last_seen_at);
CREATE INDEX engine_actions_seen ON engine_actions (scope_id, last_seen_at);

CREATE TRIGGER engine_work_scope_required BEFORE INSERT ON engine_work WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_work_scope_fixed BEFORE UPDATE OF scope_id ON engine_work WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER pr_snapshots_scope_required BEFORE INSERT ON pr_snapshots WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER pr_snapshots_scope_fixed BEFORE UPDATE OF scope_id ON pr_snapshots WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER engine_marks_scope_required BEFORE INSERT ON engine_marks WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_marks_scope_fixed BEFORE UPDATE OF scope_id ON engine_marks WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER engine_actions_scope_required BEFORE INSERT ON engine_actions WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_actions_scope_fixed BEFORE UPDATE OF scope_id ON engine_actions WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
