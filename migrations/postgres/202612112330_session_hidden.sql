-- One-shot sessions (`codex review`, `codex exec`) left behind before the bridge learned to
-- skip them, Postgres flavour. Kept in step with migrations/sqlite/202612112330_session_hidden.sql.
--
-- `hidden_at`: when the session prune (`Store::prune_idle_sessions`) found the session dead
-- and empty (no task, no message, no delegation, no handoff) and hid it from session lists.
-- A heartbeat or tool call clears it; a hidden session is purged once dead long enough.
ALTER TABLE sessions ADD COLUMN hidden_at timestamptz;
