-- The models an agent's harness reports it can run (Codex app-server `model/list`, Claude
-- Code's initialize), for `work.planning_model`'s "best". JSON array of
-- {"id", "display_name", "resolved", "is_default"}; NULL until a bridge reports one.
ALTER TABLE agents ADD COLUMN models JSONB;
ALTER TABLE agents ADD COLUMN models_at TIMESTAMPTZ;
