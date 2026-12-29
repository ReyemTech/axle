-- PR size and lead time on each merge (velocity metrics, docs/process-metrics.md). Kept in
-- step with migrations/postgres/202612290330_delivery_merge_size.sql.
--
-- `additions`, `deletions`: the lines the PR's counted files changed (lockfiles,
-- vendored files and CHANGELOG.md left out, as `followups::counted_path`). `opened_at`:
-- when the PR was opened. NULL: not recorded. The delivery engine writes them with each
-- merge; the backfill reads the stored PR snapshots (pruned after 30 days) and
-- `task_prs.opened_at`, so an older merge stays not recorded; a snapshot whose file list
-- was not read (empty and incomplete) records no size. Idempotent: it fills only
-- what is still unset.

ALTER TABLE delivery_merges ADD COLUMN additions INTEGER;
ALTER TABLE delivery_merges ADD COLUMN deletions INTEGER;
ALTER TABLE delivery_merges ADD COLUMN opened_at TEXT;

UPDATE delivery_merges
   SET opened_at = COALESCE(
       (SELECT MIN(strftime('%Y-%m-%dT%H:%M:%f000Z',
                            json_extract(ps.snapshot, '$.change.opened_at')))
          FROM pr_snapshots ps
         WHERE ps.scope_id = delivery_merges.scope_id
           AND lower(ps.repo_path) = delivery_merges.repo
           AND ps.number = delivery_merges.number
           AND json_extract(ps.snapshot, '$.change.opened_at') IS NOT NULL),
       (SELECT MIN(p.opened_at) FROM task_prs p
         WHERE p.scope_id = delivery_merges.scope_id AND p.repo = delivery_merges.repo
           AND p.number = delivery_merges.number))
 WHERE opened_at IS NULL;

UPDATE delivery_merges
   SET additions = (
           SELECT COALESCE(SUM(json_extract(f.value, '$.additions')), 0)
             FROM pr_snapshots ps, json_each(ps.snapshot, '$.change.files') f
            WHERE ps.scope_id = delivery_merges.scope_id
              AND lower(ps.repo_path) = delivery_merges.repo
              AND ps.number = delivery_merges.number
              AND NOT EXISTS (
                  SELECT 1 FROM json_each('["CHANGELOG.md","Cargo.lock","package-lock.json",
                      "npm-shrinkwrap.json","yarn.lock","pnpm-lock.yaml","bun.lockb","bun.lock",
                      "Gemfile.lock","poetry.lock","uv.lock","Pipfile.lock","composer.lock",
                      "go.sum","flake.lock","mix.lock","Package.resolved","Podfile.lock",
                      "pubspec.lock"]') n
                   WHERE json_extract(f.value, '$.path') = n.value
                      OR json_extract(f.value, '$.path') GLOB '*/' || n.value)),
       deletions = (
           SELECT COALESCE(SUM(json_extract(f.value, '$.deletions')), 0)
             FROM pr_snapshots ps, json_each(ps.snapshot, '$.change.files') f
            WHERE ps.scope_id = delivery_merges.scope_id
              AND lower(ps.repo_path) = delivery_merges.repo
              AND ps.number = delivery_merges.number
              AND NOT EXISTS (
                  SELECT 1 FROM json_each('["CHANGELOG.md","Cargo.lock","package-lock.json",
                      "npm-shrinkwrap.json","yarn.lock","pnpm-lock.yaml","bun.lockb","bun.lock",
                      "Gemfile.lock","poetry.lock","uv.lock","Pipfile.lock","composer.lock",
                      "go.sum","flake.lock","mix.lock","Package.resolved","Podfile.lock",
                      "pubspec.lock"]') n
                   WHERE json_extract(f.value, '$.path') = n.value
                      OR json_extract(f.value, '$.path') GLOB '*/' || n.value))
 WHERE additions IS NULL
   AND EXISTS (SELECT 1 FROM pr_snapshots ps
                WHERE ps.scope_id = delivery_merges.scope_id
                  AND lower(ps.repo_path) = delivery_merges.repo
                  AND ps.number = delivery_merges.number
                  AND json_type(ps.snapshot, '$.change.files') = 'array'
                  -- A file list was read, as `MergeRecord::write` requires: an empty,
                  -- incomplete list is no size.
                  AND (json_extract(ps.snapshot, '$.change.files_complete') = 1
                       OR json_array_length(ps.snapshot, '$.change.files') > 0));
