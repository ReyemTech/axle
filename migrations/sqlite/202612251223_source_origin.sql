-- Where a source subscription came from: 'official' (the official marketplace Axle subscribes
-- by default) or 'registry:<registry id>:<entry name>' (a registry skill-source entry); NULL
-- for one added on the Agent context page or with axl sources. The official marketplace is
-- withheld until approved by this marker, never by comparing with the current setting.
-- SQLite flavour; kept in step with migrations/postgres/202612251223_source_origin.sql.
-- Additive: a nullable column, and the built-in default subscription is marked once.
ALTER TABLE sources ADD COLUMN origin TEXT;
UPDATE sources SET origin = 'official'
 WHERE origin IS NULL AND lower(repo) = 'reyemtech/axle-plugins';
