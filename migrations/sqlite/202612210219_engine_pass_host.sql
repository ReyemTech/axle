-- The delivery engine's last reconcile pass names the process that ran it, SQLite flavour.
-- Kept in step with migrations/postgres/202612210219_engine_pass_host.sql.
--
-- `rollup_state` holds the engine's pass as the row `engine_pass` (`store::ENGINE_PASS`);
-- `host` and `role` say which server wrote it, so every replica's Health tab can say where
-- the engine runs. Other rows leave them NULL.
ALTER TABLE rollup_state ADD COLUMN host TEXT;
ALTER TABLE rollup_state ADD COLUMN role TEXT;
