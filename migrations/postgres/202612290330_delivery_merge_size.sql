-- PR size and lead time on each merge (velocity metrics, docs/process-metrics.md). Kept in
-- step with migrations/sqlite/202612290330_delivery_merge_size.sql.
--
-- `additions`, `deletions`: the lines the PR's counted files changed (lockfiles,
-- vendored files and CHANGELOG.md left out, as `followups::counted_path`). `opened_at`:
-- when the PR was opened. NULL: not recorded. The delivery engine writes them with each
-- merge; the backfill reads the stored PR snapshots (pruned after 30 days) and
-- `task_prs.opened_at`, so an older merge stays not recorded; a snapshot whose file list
-- was not read (empty and incomplete) records no size. It binds each scope in turn
-- (row-level security is forced) and fills only what is still unset, so a rerun is a no-op.

SET LOCAL lock_timeout = '5s';

ALTER TABLE delivery_merges ADD COLUMN additions bigint;
ALTER TABLE delivery_merges ADD COLUMN deletions bigint;
ALTER TABLE delivery_merges ADD COLUMN opened_at timestamptz;

DO $$
DECLARE
    sc uuid;
BEGIN
    FOR sc IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', sc::text, true);

        UPDATE delivery_merges m
           SET opened_at = COALESCE(
               (SELECT MIN((ps.snapshot -> 'change' ->> 'opened_at')::timestamptz)
                  FROM pr_snapshots ps
                 WHERE ps.scope_id = sc AND lower(ps.repo_path) = m.repo
                   AND ps.number = m.number
                   AND ps.snapshot -> 'change' ->> 'opened_at' IS NOT NULL),
               (SELECT MIN(p.opened_at) FROM task_prs p
                 WHERE p.scope_id = sc AND p.repo = m.repo AND p.number = m.number))
         WHERE m.scope_id = sc AND m.opened_at IS NULL;

        UPDATE delivery_merges m
           SET additions = s.additions, deletions = s.deletions
          FROM (SELECT lower(ps.repo_path) AS repo, ps.number,
                       COALESCE(SUM((f ->> 'additions')::bigint), 0) AS additions,
                       COALESCE(SUM((f ->> 'deletions')::bigint), 0) AS deletions
                  FROM pr_snapshots ps
                  LEFT JOIN LATERAL jsonb_array_elements(ps.snapshot -> 'change' -> 'files') f
                    ON regexp_replace(f ->> 'path', '^.*/', '') NOT IN (
                       'CHANGELOG.md', 'Cargo.lock', 'package-lock.json',
                       'npm-shrinkwrap.json', 'yarn.lock', 'pnpm-lock.yaml', 'bun.lockb',
                       'bun.lock', 'Gemfile.lock', 'poetry.lock', 'uv.lock', 'Pipfile.lock',
                       'composer.lock', 'go.sum', 'flake.lock', 'mix.lock',
                       'Package.resolved', 'Podfile.lock', 'pubspec.lock')
                 WHERE ps.scope_id = sc
                   AND jsonb_typeof(ps.snapshot -> 'change' -> 'files') = 'array'
                   -- A file list was read, as `MergeRecord::write` requires: an empty,
                   -- incomplete list is no size.
                   AND ((ps.snapshot -> 'change' ->> 'files_complete')::boolean IS TRUE
                        OR jsonb_array_length(ps.snapshot -> 'change' -> 'files') > 0)
                 GROUP BY lower(ps.repo_path), ps.number) s
         WHERE m.scope_id = sc AND m.additions IS NULL
           AND m.repo = s.repo AND m.number = s.number;
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
