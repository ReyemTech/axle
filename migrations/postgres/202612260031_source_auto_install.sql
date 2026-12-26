-- Whether a fleet run installs a workspace source's approved plugins itself (docs/fleets.md,
-- "Skills and plugins on a run"). The owner sets it in the UI only.
-- Postgres flavour; kept in step with migrations/sqlite/202612260031_source_auto_install.sql.
-- Additive: a column with a default.
SET LOCAL lock_timeout = '5s';
ALTER TABLE sources ADD COLUMN auto_install boolean NOT NULL DEFAULT false;
