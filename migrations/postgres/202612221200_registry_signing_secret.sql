-- The registry's signing secret for its remote fact and action calls, sealed under
-- AXL_SECRET_KEY (`axl registry secret`); NULL: none set, and nothing is sent.
ALTER TABLE extension_registries ADD COLUMN signing_secret bytea;
