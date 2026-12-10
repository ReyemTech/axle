-- The delivery engine's decisions (step 3), SQLite flavour. Kept in step with
-- migrations/postgres/202612100100_engine_decisions.sql.
--
-- `engine_actions` gains the task a decision is for and the credential its action would use
-- (a label such as `env:AXL_GITHUB_MERGE_TOKEN`, never token text). `engine_shadow_diffs`:
-- one row per (PR, head, rule) comparing the engine's decision with what the old poller did.

ALTER TABLE engine_actions ADD COLUMN task_id TEXT;
ALTER TABLE engine_actions ADD COLUMN credential TEXT;
CREATE INDEX engine_actions_task ON engine_actions (scope_id, task_id, last_seen_at);

CREATE TABLE engine_shadow_diffs (
    scope_id         TEXT NOT NULL DEFAULT '',
    id               TEXT PRIMARY KEY,
    forge            TEXT NOT NULL,
    host             TEXT NOT NULL,
    repo_path        TEXT NOT NULL,
    number           INTEGER NOT NULL,
    head_sha         TEXT NOT NULL,
    rule             TEXT NOT NULL,
    task_id          TEXT,
    verdict          TEXT NOT NULL CHECK (verdict IN ('match', 'engine_only', 'old_only', 'mismatch')),
    engine_decision  TEXT NOT NULL CHECK (engine_decision IN ('action', 'skip')),
    engine_reason    TEXT NOT NULL,
    old_reason       TEXT NOT NULL,
    engine_kind      TEXT,
    old_kind         TEXT,
    engine_action_id TEXT,
    first_seen_at    TEXT NOT NULL,
    last_seen_at     TEXT NOT NULL,
    seen_count       INTEGER NOT NULL DEFAULT 1,
    UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)
);
CREATE INDEX engine_shadow_diffs_seen ON engine_shadow_diffs (scope_id, last_seen_at);

CREATE TRIGGER engine_shadow_diffs_scope_required BEFORE INSERT ON engine_shadow_diffs WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_shadow_diffs_scope_fixed BEFORE UPDATE OF scope_id ON engine_shadow_diffs WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
