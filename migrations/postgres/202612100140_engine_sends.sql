-- The delivery engine's send ledger (delivery engine step 7), Postgres flavour. Kept in step
-- with migrations/sqlite/202612100140_engine_sends.sql.
--
-- `engine_sends`: one row per action the engine performs for real, keyed by
-- `<task id>/<idempotency key>`. A claim moves it to `sending` under a lease before the
-- action; the attempt ends it as `sent`, `skipped` or `failed` (with the next retry time).
-- The backfill seeds `sent` rows (`backfilled`) for actions the old poller already made.
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy. It references no other table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE engine_sends (
    scope_id        uuid NOT NULL DEFAULT axl_current_scope(),
    send_key        text NOT NULL,
    forge           text NOT NULL,
    host            text NOT NULL,
    repo_path       text NOT NULL,
    number          bigint NOT NULL,
    head_sha        text NOT NULL,
    rule            text NOT NULL,
    action_kind     text NOT NULL,
    task_id         uuid,
    state           text NOT NULL,
    attempts        bigint NOT NULL DEFAULT 0,
    lease_until     timestamptz,
    next_attempt_at timestamptz,
    error_class     text,
    reason          text NOT NULL DEFAULT '',
    backfilled      boolean NOT NULL DEFAULT false,
    claimed_at      timestamptz,
    finished_at     timestamptz,
    created_at      timestamptz NOT NULL,
    updated_at      timestamptz NOT NULL,
    PRIMARY KEY (scope_id, send_key)
);
CREATE INDEX engine_sends_pr ON engine_sends (scope_id, forge, host, repo_path, number);

ALTER TABLE engine_sends ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_sends FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_sends
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
