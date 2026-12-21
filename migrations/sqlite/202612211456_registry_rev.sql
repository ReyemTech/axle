-- The revision a registry was added at (`axl registry add owner/repo@rev`), written only by
-- a successful add; NULL: the default branch. And the per-registry snapshot history read
-- that checks a republished version against every earlier read.
ALTER TABLE extension_registries ADD COLUMN rev TEXT;
CREATE INDEX config_snapshots_scope_source ON config_snapshots(scope_id, source_id, created_at);
