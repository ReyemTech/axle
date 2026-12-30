-- Engine actions by rule, newest first: serves the label-notice read (`list_engine_actions`
-- with a rule and outcome, `ORDER BY first_seen_at DESC, id DESC LIMIT 1`) and bounds
-- `engine_dequeue_removal_counts_since` to its rule's rows. Additive only. Kept in step with
-- migrations/sqlite/202612301821_engine_actions_rule_index.sql.
SET LOCAL lock_timeout = '5s';
CREATE INDEX engine_actions_rule ON engine_actions (scope_id, rule, first_seen_at DESC, id DESC);
