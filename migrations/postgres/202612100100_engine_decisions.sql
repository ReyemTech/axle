-- The delivery engine's decisions (step 3), PostgreSQL flavour. Kept in step with
-- migrations/sqlite/202612100100_engine_decisions.sql.
--
-- `engine_actions` gains the task a decision is for and the credential its action would use
-- (a label such as `env:AXL_GITHUB_MERGE_TOKEN`, never token text). `engine_shadow_diffs`:
-- one row per (PR, head, rule) comparing the engine's decision with what the old poller did.
-- It is scoped: `scope_id` defaults to the bound scope, row-level security is enabled and
-- forced under the `axl_scope` policy. It references no other table.

SET LOCAL lock_timeout = '5s';

ALTER TABLE engine_actions ADD COLUMN task_id uuid;
ALTER TABLE engine_actions ADD COLUMN credential text;
CREATE INDEX engine_actions_task ON engine_actions (scope_id, task_id, last_seen_at);

CREATE TABLE engine_shadow_diffs (
    scope_id         uuid NOT NULL DEFAULT axl_current_scope(),
    id               uuid PRIMARY KEY,
    forge            text NOT NULL,
    host             text NOT NULL,
    repo_path        text NOT NULL,
    number           bigint NOT NULL,
    head_sha         text NOT NULL,
    rule             text NOT NULL,
    task_id          uuid,
    verdict          text NOT NULL CHECK (verdict IN ('match', 'engine_only', 'old_only', 'mismatch')),
    engine_decision  text NOT NULL CHECK (engine_decision IN ('action', 'skip')),
    engine_reason    text NOT NULL,
    old_reason       text NOT NULL,
    engine_kind      text,
    old_kind         text,
    engine_action_id uuid,
    first_seen_at    timestamptz NOT NULL,
    last_seen_at     timestamptz NOT NULL,
    seen_count       integer NOT NULL DEFAULT 1,
    UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)
);
CREATE INDEX engine_shadow_diffs_seen ON engine_shadow_diffs (scope_id, last_seen_at);

ALTER TABLE engine_shadow_diffs ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_shadow_diffs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_shadow_diffs
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
