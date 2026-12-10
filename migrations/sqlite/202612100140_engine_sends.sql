-- The delivery engine's send ledger (delivery engine step 7), SQLite flavour. Kept in step
-- with migrations/postgres/202612100140_engine_sends.sql.
--
-- `engine_sends`: one row per action the engine performs for real, keyed by
-- `<task id>/<idempotency key>`. A claim moves it to `sending` under a lease before the
-- action; the attempt ends it as `sent`, `skipped` or `failed` (with the next retry time).
-- The backfill seeds `sent` rows (`backfilled` = 1) for actions the old poller already made.

CREATE TABLE engine_sends (
    scope_id        TEXT NOT NULL DEFAULT '',
    send_key        TEXT NOT NULL,
    forge           TEXT NOT NULL,
    host            TEXT NOT NULL,
    repo_path       TEXT NOT NULL,
    number          INTEGER NOT NULL,
    head_sha        TEXT NOT NULL,
    rule            TEXT NOT NULL,
    action_kind     TEXT NOT NULL,
    task_id         TEXT,
    state           TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    lease_until     TEXT,
    next_attempt_at TEXT,
    error_class     TEXT,
    reason          TEXT NOT NULL DEFAULT '',
    backfilled      INTEGER NOT NULL DEFAULT 0,
    claimed_at      TEXT,
    finished_at     TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (scope_id, send_key)
);
CREATE INDEX engine_sends_pr ON engine_sends (scope_id, forge, host, repo_path, number);

CREATE TRIGGER engine_sends_scope_required BEFORE INSERT ON engine_sends WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_sends_scope_fixed BEFORE UPDATE OF scope_id ON engine_sends WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
