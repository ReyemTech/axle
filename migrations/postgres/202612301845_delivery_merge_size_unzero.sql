-- Null the false zero sizes on earlier merges. Kept in step with
-- migrations/sqlite/202612301845_delivery_merge_size_unzero.sql.
--
-- Until this release the engine built a PR's files from `GET /pulls/{n}/files` with 0
-- additions and 0 deletions per file, so a merge whose file list came from there recorded
-- a size of (0, 0), and the 202612290330 backfill summed the same zeros. A (0, 0) merge
-- that changed files, before this migration's own timestamp, is "not recorded" (NULL)
-- instead. Data only; it binds each scope in turn (row-level security is forced), and a
-- rerun matches nothing.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    sc uuid;
BEGIN
    FOR sc IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', sc::text, true);

        UPDATE delivery_merges m
           SET additions = NULL, deletions = NULL
         WHERE m.scope_id = sc AND m.additions = 0 AND m.deletions = 0
           AND m.merged_at < '2026-12-30T18:45:00Z'::timestamptz
           AND EXISTS (SELECT 1 FROM delivery_merge_files f
                        WHERE f.scope_id = sc AND f.repo = m.repo AND f.number = m.number);
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
