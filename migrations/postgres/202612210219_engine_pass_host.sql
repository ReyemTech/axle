-- The delivery engine's last reconcile pass names the process that ran it, Postgres flavour.
-- Kept in step with migrations/sqlite/202612210219_engine_pass_host.sql.
--
-- `rollup_state` holds the engine's pass as the row `engine_pass` (`store::ENGINE_PASS`);
-- `host` and `role` say which server wrote it, so every replica's Health tab can say where
-- the engine runs. Other rows leave them NULL.
SET LOCAL lock_timeout = '5s';
ALTER TABLE rollup_state ADD COLUMN host text;
ALTER TABLE rollup_state ADD COLUMN role text;
