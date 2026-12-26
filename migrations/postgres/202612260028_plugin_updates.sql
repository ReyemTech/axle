-- Agent context, steps 17+18: asking to update an installed plugin. `auto_update` is whether
-- the harness updates the plugin's marketplace on its own (NULL: not reported); `version` is
-- the approved version (manifest version, else commit) an answer was given at, so "Skip this
-- version" is remembered per version. Additive only: two nullable columns, no rows written.
SET LOCAL lock_timeout = '5s';
ALTER TABLE plugin_installs ADD COLUMN auto_update boolean;
ALTER TABLE plugin_answers ADD COLUMN version text;
