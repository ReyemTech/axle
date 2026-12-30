-- Null the false zero sizes on earlier merges. Kept in step with
-- migrations/postgres/202612301845_delivery_merge_size_unzero.sql.
--
-- Until this release the engine built a PR's files from `GET /pulls/{n}/files` with 0
-- additions and 0 deletions per file, so a merge whose file list came from there recorded
-- a size of (0, 0), and the 202612290330 backfill summed the same zeros. A (0, 0) merge
-- that changed files, before this migration's own timestamp, is "not recorded" (NULL)
-- instead. Data only; a rerun matches nothing.

UPDATE delivery_merges
   SET additions = NULL, deletions = NULL
 WHERE additions = 0 AND deletions = 0
   AND merged_at < '2026-12-30T18:45:00.000000Z'
   AND EXISTS (SELECT 1 FROM delivery_merge_files f
                WHERE f.scope_id = delivery_merges.scope_id
                  AND f.repo = delivery_merges.repo
                  AND f.number = delivery_merges.number);
