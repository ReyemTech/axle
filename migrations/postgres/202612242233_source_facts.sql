-- What GitHub reports about a source, read when it is added or refreshed: its licence (SPDX id)
-- and how many commits its ref is ahead of the served commit (behind_of), for the Agent
-- context page. Postgres flavour; kept in step with migrations/sqlite/202612242233_source_facts.sql.
-- Additive only: nullable columns, no rows written.
SET LOCAL lock_timeout = '5s';
ALTER TABLE sources ADD COLUMN license text;
ALTER TABLE sources ADD COLUMN behind_by bigint;
ALTER TABLE sources ADD COLUMN behind_of text;
