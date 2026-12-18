-- PRs their repository no longer has (the forge answered "not found" for the number while
-- the repository was readable), SQLite flavour. Kept in step with
-- migrations/postgres/202612180119_pr_gone.sql.
--
-- One row per PR, keyed like `pr_snapshots`; `gone_at` is when the read that last found it
-- gone started. The observer does not read a gone PR again (nor do the rules act on it)
-- until the mark is `observe::GONE_RECHECK` old, a webhook or an owner asks, or a read
-- finds it again, which deletes the row. Additive only: a new table, no rows written.
CREATE TABLE pr_gone (
    scope_id  TEXT NOT NULL DEFAULT '',
    forge     TEXT NOT NULL,
    host      TEXT NOT NULL,
    repo_path TEXT NOT NULL,
    number    INTEGER NOT NULL,
    gone_at   TEXT NOT NULL,
    PRIMARY KEY (scope_id, forge, host, repo_path, number)
);
CREATE TRIGGER pr_gone_scope_required BEFORE INSERT ON pr_gone WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER pr_gone_scope_fixed BEFORE UPDATE OF scope_id ON pr_gone WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
