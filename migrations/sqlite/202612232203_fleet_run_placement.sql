-- Fleet run placement: a run may name the node it runs on and the labels that node must
-- carry. NULL means any. Additive only: two nullable columns, no rows written; an older
-- replica ignores them during a rollout.
ALTER TABLE fleet_runs ADD COLUMN require_node TEXT;
-- A JSON array of label strings.
ALTER TABLE fleet_runs ADD COLUMN require_labels_json TEXT;
