-- Settings step 2 (docs/superpowers/specs/2026-11-28-settings-design.md), Postgres flavour:
-- the per-project wake setting `project_wake_settings.auto_start` becomes the setting
-- `work.auto_start_peer_requests`. Kept in step with
-- migrations/sqlite/202611281200_auto_start_to_settings.sql.
--
-- Every stored value is copied, on or off, so each project keeps the behaviour it had. Only
-- live projects' rows are copied: a folded project's row was never read (reads resolve to
-- the survivor). A project that already sets the key in `settings` keeps that value. Each
-- copy is logged in `setting_events` with actor `migration`, at the wake row's own
-- `updated_at` (migrations have no clock).
INSERT INTO setting_events (scope, key, value, previous, at, actor)
SELECT w.project_id::text, 'work.auto_start_peer_requests', to_jsonb(w.auto_start), NULL,
       w.updated_at, 'migration'
  FROM project_wake_settings w
  JOIN projects p ON p.id = w.project_id AND p.merged_into IS NULL
 WHERE NOT EXISTS (SELECT 1 FROM settings s
                    WHERE s.scope = w.project_id::text
                      AND s.key = 'work.auto_start_peer_requests')
 ORDER BY w.project_id;

INSERT INTO settings (scope, key, value, updated_at, updated_by)
SELECT w.project_id::text, 'work.auto_start_peer_requests', to_jsonb(w.auto_start),
       w.updated_at, 'migration'
  FROM project_wake_settings w
  JOIN projects p ON p.id = w.project_id AND p.merged_into IS NULL
 WHERE NOT EXISTS (SELECT 1 FROM settings s
                    WHERE s.scope = w.project_id::text
                      AND s.key = 'work.auto_start_peer_requests');

-- The setting is the one source now.
ALTER TABLE project_wake_settings DROP COLUMN auto_start;
