-- Delivery merges: the facts behind the follow-up rate (see `delivery::followups` and
-- docs/process-metrics.md). Kept in step with
-- migrations/sqlite/202612132230_delivery_merges.sql.
--
-- `delivery_merges`: one row per PR merged into its repo's default branch (`repo` is
-- `owner/name`, lowercase, as `task_prs.repo`). `merged_by_kind` is `ui` (the task page),
-- `auto` (Axle's auto-merge) or `forge` (anyone else). `is_release`: a `release-plz-*`
-- source branch (not counted as a merge). `is_revert`, `reverts_sha`, `reverts_number`: what
-- the title and body say it reverts. `followup_of_number` / `followup_kind`: the earlier
-- merge of the same repo this one reverted or fixed forward within seven days.
-- `project_id`: the project of the task holding the PR, else of the repo (no foreign key:
-- a fact that outlives a project merge's remap is still a fact). `observed_at`: when the
-- observation last written was taken (NULL for a backfilled row); an older one is ignored.
--
-- `delivery_merge_files`: each merge's changed files that a fix-forward's overlap counts
-- (lockfiles and CHANGELOG.md left out), with the merge's time for the path lookup.
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy. The backfill binds each scope in turn. It reads the merged
-- PR snapshots (title, files) and the merged `task_prs` rows (no files). Neither holds a PR
-- body, so a backfilled revert is known by its title only and links to nothing; the
-- backfill links fix-forwards exactly as `delivery::followups::link` does.

SET LOCAL lock_timeout = '5s';

CREATE TABLE delivery_merges (
    scope_id           uuid NOT NULL DEFAULT axl_current_scope(),
    project_id         uuid,
    repo               text NOT NULL,
    number             bigint NOT NULL,
    title              text NOT NULL,
    merge_sha          text,
    merged_at          timestamptz NOT NULL,
    merged_by_kind     text NOT NULL CHECK (merged_by_kind IN ('ui', 'auto', 'forge')),
    is_release         boolean NOT NULL DEFAULT false,
    is_revert          boolean NOT NULL DEFAULT false,
    reverts_sha        text,
    reverts_number     bigint,
    followup_of_number bigint,
    followup_kind      text CHECK (followup_kind IN ('revert', 'fix_forward')),
    observed_at        timestamptz,
    PRIMARY KEY (scope_id, repo, number)
);
CREATE INDEX delivery_merges_merged ON delivery_merges (scope_id, merged_at);
CREATE INDEX delivery_merges_repo ON delivery_merges (scope_id, repo, merged_at);
CREATE INDEX delivery_merges_followup ON delivery_merges (scope_id, repo, followup_of_number);

CREATE TABLE delivery_merge_files (
    scope_id  uuid NOT NULL DEFAULT axl_current_scope(),
    repo      text NOT NULL,
    number    bigint NOT NULL,
    path      text NOT NULL,
    merged_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, repo, number, path)
);
CREATE INDEX delivery_merge_files_path ON delivery_merge_files (scope_id, repo, path, merged_at);

ALTER TABLE delivery_merges ENABLE ROW LEVEL SECURITY;
ALTER TABLE delivery_merges FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON delivery_merges
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
ALTER TABLE delivery_merge_files ENABLE ROW LEVEL SECURITY;
ALTER TABLE delivery_merge_files FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON delivery_merge_files
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

DO $$
DECLARE
    sc uuid;
BEGIN
    FOR sc IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', sc::text, true);

        -- Merged PR snapshots whose target is the default branch.
        INSERT INTO delivery_merges (scope_id, project_id, repo, number, title, merge_sha,
                                     merged_at, merged_by_kind, is_release, is_revert)
        SELECT sc,
               COALESCE(
                   (SELECT p.project_id FROM task_prs p
                     WHERE p.scope_id = sc AND p.repo = m.repo AND p.number = m.number
                     LIMIT 1),
                   (SELECT d.project_id FROM project_delivery d
                     WHERE d.scope_id = sc AND lower(d.repo) = m.repo
                     ORDER BY d.project_id LIMIT 1),
                   (SELECT f.project_id FROM project_forge_repos f
                     WHERE f.scope_id = sc AND lower(f.full_name) = m.repo AND f.visible
                     ORDER BY f.project_id LIMIT 1)),
               m.repo, m.number, m.title, m.merge_sha, m.merged_at,
               CASE
                   WHEN EXISTS (SELECT 1 FROM task_events e
                                 WHERE e.scope_id = sc AND e.kind = 'auto_merged'
                                   AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                                      WHERE p.scope_id = sc AND p.repo = m.repo)
                                   AND jsonb_typeof(e.payload -> 'numbers') = 'array'
                                   AND (e.payload -> 'numbers') @> to_jsonb(m.number))
                       THEN 'auto'
                   WHEN EXISTS (SELECT 1 FROM task_events e
                                 WHERE e.scope_id = sc AND e.kind = 'merged_from_ui'
                                   AND e.payload ->> 'number' = m.number::text
                                   AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                                      WHERE p.scope_id = sc AND p.repo = m.repo
                                                        AND p.number = m.number))
                       THEN 'ui'
                   ELSE 'forge'
               END,
               m.source_branch LIKE 'release-plz-%',
               (m.title LIKE 'Revert "%' OR m.title ~ '^revert(\(.+\))?!?:')
          FROM (SELECT lower(s.repo_path) AS repo, s.number,
                       COALESCE(s.snapshot -> 'change' ->> 'title', '') AS title,
                       s.snapshot -> 'change' ->> 'merge_commit_sha' AS merge_sha,
                       (s.snapshot -> 'change' ->> 'merged_at')::timestamptz AS merged_at,
                       COALESCE(s.snapshot -> 'change' ->> 'source_branch', '')
                           AS source_branch
                  FROM pr_snapshots s
                 WHERE s.scope_id = sc AND s.state = 'merged'
                   AND s.snapshot -> 'change' ->> 'merged_at' IS NOT NULL
                   AND s.snapshot -> 'change' ->> 'target_branch'
                       = COALESCE(s.snapshot -> 'change' ->> 'default_branch',
                                  s.snapshot -> 'main' ->> 'branch')) m
        ON CONFLICT (scope_id, repo, number) DO NOTHING;

        -- A renamed file counts by its old path too (`previous_path`).
        INSERT INTO delivery_merge_files (scope_id, repo, number, path, merged_at)
        SELECT DISTINCT sc, dm.repo, dm.number, p.path, dm.merged_at
          FROM pr_snapshots s
          JOIN delivery_merges dm
            ON dm.scope_id = sc AND dm.repo = lower(s.repo_path) AND dm.number = s.number
          CROSS JOIN LATERAL jsonb_array_elements(
              CASE WHEN jsonb_typeof(s.snapshot -> 'change' -> 'files') = 'array'
                   THEN s.snapshot -> 'change' -> 'files' ELSE '[]'::jsonb END) f
          CROSS JOIN LATERAL (VALUES (f ->> 'path'), (f ->> 'previous_path')) p(path)
         WHERE s.scope_id = sc AND s.state = 'merged'
           AND p.path IS NOT NULL
           AND regexp_replace(p.path, '^.*/', '') NOT IN (
               'CHANGELOG.md', 'Cargo.lock', 'package-lock.json', 'npm-shrinkwrap.json',
               'yarn.lock', 'pnpm-lock.yaml', 'bun.lockb', 'bun.lock', 'Gemfile.lock',
               'poetry.lock', 'uv.lock', 'Pipfile.lock', 'composer.lock', 'go.sum',
               'flake.lock', 'mix.lock', 'Package.resolved', 'Podfile.lock', 'pubspec.lock')
        ON CONFLICT (scope_id, repo, number, path) DO NOTHING;

        -- Merged PR rows no snapshot covers (no files). A row without a recorded default
        -- branch counts when it merged into `main` or `master`.
        INSERT INTO delivery_merges (scope_id, project_id, repo, number, title, merge_sha,
                                     merged_at, merged_by_kind, is_release, is_revert)
        SELECT sc, p.project_id, p.repo, p.number, COALESCE(p.title, ''), p.merge_commit_sha,
               p.merged_at,
               CASE
                   WHEN EXISTS (SELECT 1 FROM task_events e
                                 WHERE e.scope_id = sc AND e.kind = 'auto_merged'
                                   AND e.task_id IN (SELECT q.task_id FROM task_prs q
                                                      WHERE q.scope_id = sc AND q.repo = p.repo)
                                   AND jsonb_typeof(e.payload -> 'numbers') = 'array'
                                   AND (e.payload -> 'numbers') @> to_jsonb(p.number))
                       THEN 'auto'
                   WHEN EXISTS (SELECT 1 FROM task_events e
                                 WHERE e.scope_id = sc AND e.kind = 'merged_from_ui'
                                   AND e.task_id = p.task_id
                                   AND e.payload ->> 'number' = p.number::text)
                       THEN 'ui'
                   ELSE 'forge'
               END,
               COALESCE(p.head_ref, '') LIKE 'release-plz-%',
               (COALESCE(p.title, '') LIKE 'Revert "%'
                OR COALESCE(p.title, '') ~ '^revert(\(.+\))?!?:')
          FROM task_prs p
         WHERE p.scope_id = sc AND p.state = 'merged' AND p.number IS NOT NULL
           AND p.merged_at IS NOT NULL
           AND (p.base_ref = p.default_branch
                OR (p.default_branch IS NULL AND p.base_ref IN ('main', 'master')))
        ON CONFLICT (scope_id, repo, number) DO NOTHING;

        ANALYZE delivery_merges;
        ANALYZE delivery_merge_files;

        -- Fix-forwards: a non-revert, non-release merge titled `fix…` credits the most
        -- recent earlier merge (by merged_at, then number) of its repo, at most seven days
        -- before it, that shares a counted file.
        UPDATE delivery_merges f
           SET followup_of_number = (
                   SELECT m.number FROM delivery_merges m
                    WHERE m.scope_id = sc AND m.repo = f.repo AND NOT m.is_release
                      AND m.number <> f.number
                      AND (m.merged_at, m.number) < (f.merged_at, f.number)
                      AND m.merged_at >= f.merged_at - interval '7 days'
                      AND EXISTS (SELECT 1 FROM delivery_merge_files a
                                    JOIN delivery_merge_files b
                                      ON b.scope_id = a.scope_id AND b.repo = a.repo
                                     AND b.path = a.path
                                   WHERE a.scope_id = sc AND a.repo = m.repo
                                     AND a.number = m.number AND b.number = f.number)
                    ORDER BY m.merged_at DESC, m.number DESC
                    LIMIT 1)
         WHERE f.scope_id = sc AND NOT f.is_release AND NOT f.is_revert
           AND lower(left(f.title, 3)) = 'fix';
        UPDATE delivery_merges SET followup_kind = 'fix_forward'
         WHERE scope_id = sc AND followup_of_number IS NOT NULL;
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
