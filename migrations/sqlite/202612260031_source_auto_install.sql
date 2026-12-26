-- Whether a fleet run installs a workspace source's approved plugins itself (docs/fleets.md,
-- "Skills and plugins on a run"). The owner sets it in the UI only.
-- SQLite flavour; kept in step with migrations/postgres/202612260031_source_auto_install.sql.
-- Additive: a column with a default.
ALTER TABLE sources ADD COLUMN auto_install INTEGER NOT NULL DEFAULT 0;
