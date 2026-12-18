-- PRs their repository no longer has (the forge answered "not found" for the number while
-- the repository was readable), Postgres flavour. Kept in step with
-- migrations/sqlite/202612180119_pr_gone.sql.
--
-- One row per PR, keyed like `pr_snapshots`; `gone_at` is when the read that last found it
-- gone started. The observer does not read a gone PR again (nor do the rules act on it)
-- until the mark is `observe::GONE_RECHECK` old, a webhook or an owner asks, or a read
-- finds it again, which deletes the row. Additive only: a new table, no rows written. It references no table.
SET LOCAL lock_timeout = '5s';
CREATE TABLE pr_gone (
    scope_id  uuid NOT NULL DEFAULT axl_current_scope(),
    forge     text NOT NULL,
    host      text NOT NULL,
    repo_path text NOT NULL,
    number    bigint NOT NULL,
    gone_at   timestamptz NOT NULL,
    PRIMARY KEY (scope_id, forge, host, repo_path, number)
);
ALTER TABLE pr_gone ENABLE ROW LEVEL SECURITY;
ALTER TABLE pr_gone FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON pr_gone
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
