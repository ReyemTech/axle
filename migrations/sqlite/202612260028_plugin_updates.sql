-- Agent context, steps 17+18: asking to update an installed plugin. SQLite flavour; kept in
-- step with migrations/postgres/202612260028_plugin_updates.sql (see there for the columns).
-- Additive only: two nullable columns, no rows written.
ALTER TABLE plugin_installs ADD COLUMN auto_update INTEGER;
ALTER TABLE plugin_answers ADD COLUMN version TEXT;
