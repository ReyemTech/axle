-- Agent instructions (docs/concepts.md, "Agent context"), Postgres flavour. Kept in step
-- with migrations/sqlite/202612190342_session_bundle_rev.sql.
--
-- `bundle_rev`: the digest of the composed instructions this session last received from
-- `GET /v1/context` or `whoami`; NULL until it asks. Nullable, so older releases never
-- write it.
ALTER TABLE sessions ADD COLUMN bundle_rev TEXT;
