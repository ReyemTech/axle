-- Where a source subscription came from: 'official' for the official marketplace Axle
-- subscribes by default, NULL otherwise (set only when the row is created). The official
-- marketplace is withheld until approved by this marker, never by comparing with the current
-- setting.
-- Postgres flavour; kept in step with migrations/sqlite/202612251223_source_origin.sql.
-- Additive: a nullable column, and the built-in default subscription is marked once.
SET LOCAL lock_timeout = '5s';
ALTER TABLE sources ADD COLUMN origin text;

DO $$ DECLARE s uuid; BEGIN
  FOR s IN SELECT id FROM scopes ORDER BY id LOOP
    PERFORM set_config('axl.scope_id', s::text, true);
    UPDATE sources SET origin = 'official'
     WHERE scope_id = s AND origin IS NULL AND lower(repo) = 'reyemtech/axle-plugins';
  END LOOP;
  PERFORM set_config('axl.scope_id', '', true);
END $$;
