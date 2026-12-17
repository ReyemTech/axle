-- Declared agent capability profiles (task sizing and fit): one JSON object per agent,
-- `{"<capability id>": {"state": "capable"|"incapable"|"unknown", "note": "…"}}`. Empty is
-- unknown everywhere. Additive with a default, so an older axl keeps writing agents.
ALTER TABLE agents ADD COLUMN capabilities_json JSONB NOT NULL DEFAULT '{}'::jsonb;
