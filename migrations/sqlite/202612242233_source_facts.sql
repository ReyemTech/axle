-- What GitHub reports about a source, read when it is added or refreshed: its licence (SPDX id)
-- and how many commits its ref is ahead of the served commit (behind_of), for the Agent
-- context page. SQLite flavour; kept in step with migrations/postgres/202612242233_source_facts.sql.
-- Additive only: nullable columns, no rows written.
ALTER TABLE sources ADD COLUMN license TEXT;
ALTER TABLE sources ADD COLUMN behind_by INTEGER;
ALTER TABLE sources ADD COLUMN behind_of TEXT;
