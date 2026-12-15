-- Delivery merges: the facts behind the follow-up rate (see `delivery::followups` and
-- docs/process-metrics.md). Kept in step with
-- migrations/postgres/202612132230_delivery_merges.sql.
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
-- The delivery engine records each merged PR it observes. The backfill reads the merged
-- PR snapshots (title, files) and the merged `task_prs` rows (no files). Neither holds a PR
-- body, so a backfilled revert is known by its title only and links to nothing; the
-- backfill links fix-forwards exactly as `delivery::followups::link` does.

CREATE TABLE delivery_merges (
    scope_id           TEXT NOT NULL DEFAULT '',
    project_id         TEXT,
    repo               TEXT NOT NULL,
    number             INTEGER NOT NULL,
    title              TEXT NOT NULL,
    merge_sha          TEXT,
    merged_at          TEXT NOT NULL,
    merged_by_kind     TEXT NOT NULL CHECK (merged_by_kind IN ('ui', 'auto', 'forge')),
    is_release         INTEGER NOT NULL DEFAULT 0 CHECK (is_release IN (0, 1)),
    is_revert          INTEGER NOT NULL DEFAULT 0 CHECK (is_revert IN (0, 1)),
    reverts_sha        TEXT,
    reverts_number     INTEGER,
    followup_of_number INTEGER,
    followup_kind      TEXT CHECK (followup_kind IN ('revert', 'fix_forward')),
    observed_at        TEXT,
    PRIMARY KEY (scope_id, repo, number)
);
CREATE INDEX delivery_merges_merged ON delivery_merges (scope_id, merged_at);
CREATE INDEX delivery_merges_repo ON delivery_merges (scope_id, repo, merged_at);
CREATE INDEX delivery_merges_followup ON delivery_merges (scope_id, repo, followup_of_number);

CREATE TABLE delivery_merge_files (
    scope_id  TEXT NOT NULL DEFAULT '',
    repo      TEXT NOT NULL,
    number    INTEGER NOT NULL,
    path      TEXT NOT NULL,
    merged_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, repo, number, path)
);
CREATE INDEX delivery_merge_files_path ON delivery_merge_files (scope_id, repo, path, merged_at);

CREATE TRIGGER delivery_merges_scope_required BEFORE INSERT ON delivery_merges WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_merges_scope_fixed BEFORE UPDATE OF scope_id ON delivery_merges WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER delivery_merge_files_scope_required BEFORE INSERT ON delivery_merge_files WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_merge_files_scope_fixed BEFORE UPDATE OF scope_id ON delivery_merge_files WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

-- Patched (axl-be73986e): which PR numbers each repo's `auto_merged` events name, expanded
-- once from their `numbers` arrays and indexed, instead of scanning every event of the repo's
-- tasks for each merge (quadratic: about 200 s at 16,000 merges). `number` is INTEGER so a
-- lookup takes the index and compares as the original's `j.value = number` did.
CREATE TEMP TABLE delivery_merges_auto (scope_id TEXT NOT NULL, repo TEXT NOT NULL, number INTEGER);
INSERT INTO temp.delivery_merges_auto (scope_id, repo, number)
SELECT DISTINCT e.scope_id, p.repo, j.value
  FROM task_prs p
  -- CROSS JOIN keeps this order: each PR's task finds its events by the
  -- (scope_id, task_id, kind) index; without statistics SQLite would otherwise scan the
  -- events and read every task_prs row of the scope for each.
  CROSS JOIN task_events e
    ON e.scope_id = p.scope_id AND e.task_id = p.task_id AND e.kind = 'auto_merged'
  JOIN json_each(e.payload, '$.numbers') j;
CREATE INDEX temp.delivery_merges_auto_key ON delivery_merges_auto (scope_id, repo, number);

-- Merged PR snapshots whose target is the default branch.
INSERT INTO delivery_merges (scope_id, project_id, repo, number, title, merge_sha, merged_at,
                             merged_by_kind, is_release, is_revert)
SELECT m.scope_id,
       COALESCE(
           (SELECT p.project_id FROM task_prs p
             WHERE p.scope_id = m.scope_id AND p.repo = m.repo AND p.number = m.number
             LIMIT 1),
           (SELECT d.project_id FROM project_delivery d
             WHERE d.scope_id = m.scope_id AND lower(d.repo) = m.repo
             ORDER BY d.project_id LIMIT 1),
           (SELECT f.project_id FROM project_forge_repos f
             WHERE f.scope_id = m.scope_id AND lower(f.full_name) = m.repo AND f.visible = 1
             ORDER BY f.project_id LIMIT 1)),
       m.repo, m.number, m.title, m.merge_sha, m.merged_at,
       CASE
           WHEN EXISTS (SELECT 1 FROM temp.delivery_merges_auto x
                         WHERE x.scope_id = m.scope_id AND x.repo = m.repo
                           AND x.number = m.number)
               THEN 'auto'
           WHEN EXISTS (SELECT 1 FROM task_events e
                         WHERE e.scope_id = m.scope_id AND e.kind = 'merged_from_ui'
                           AND json_extract(e.payload, '$.number') = m.number
                           AND e.task_id IN (SELECT p.task_id FROM task_prs p
                                              WHERE p.scope_id = m.scope_id AND p.repo = m.repo
                                                AND p.number = m.number))
               THEN 'ui'
           ELSE 'forge'
       END,
       m.source_branch GLOB 'release-plz-*',
       (m.title GLOB 'Revert "*' OR m.title GLOB 'revert:*' OR m.title GLOB 'revert!:*'
        OR m.title GLOB 'revert(?*):*' OR m.title GLOB 'revert(?*)!:*')
  FROM (SELECT s.scope_id, lower(s.repo_path) AS repo, s.number,
               COALESCE(json_extract(s.snapshot, '$.change.title'), '') AS title,
               json_extract(s.snapshot, '$.change.merge_commit_sha') AS merge_sha,
               strftime('%Y-%m-%dT%H:%M:%f000Z',
                        json_extract(s.snapshot, '$.change.merged_at')) AS merged_at,
               COALESCE(json_extract(s.snapshot, '$.change.source_branch'), '') AS source_branch
          FROM pr_snapshots s
         WHERE s.state = 'merged'
           AND json_extract(s.snapshot, '$.change.merged_at') IS NOT NULL
           AND json_extract(s.snapshot, '$.change.target_branch')
               = COALESCE(json_extract(s.snapshot, '$.change.default_branch'),
                          json_extract(s.snapshot, '$.main.branch'))) m
 WHERE m.merged_at IS NOT NULL
ON CONFLICT (scope_id, repo, number) DO NOTHING;

WITH ignored(name) AS (VALUES
    ('CHANGELOG.md'), ('Cargo.lock'), ('package-lock.json'), ('npm-shrinkwrap.json'),
    ('yarn.lock'), ('pnpm-lock.yaml'), ('bun.lockb'), ('bun.lock'), ('Gemfile.lock'),
    ('poetry.lock'), ('uv.lock'), ('Pipfile.lock'), ('composer.lock'), ('go.sum'),
    ('flake.lock'), ('mix.lock'), ('Package.resolved'), ('Podfile.lock'), ('pubspec.lock'))
-- A renamed file counts by its old path too (`previous_path`).
INSERT INTO delivery_merge_files (scope_id, repo, number, path, merged_at)
SELECT DISTINCT x.scope_id, x.repo, x.number, x.path, x.merged_at
  FROM (SELECT dm.scope_id, dm.repo, dm.number, json_extract(f.value, k.key) AS path,
               dm.merged_at
          FROM pr_snapshots s
          JOIN delivery_merges dm
            ON dm.scope_id = s.scope_id AND dm.repo = lower(s.repo_path) AND dm.number = s.number
          JOIN json_each(s.snapshot, '$.change.files') f
          JOIN (SELECT '$.path' AS key UNION ALL SELECT '$.previous_path') k
         WHERE s.state = 'merged') x
 WHERE x.path IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM ignored i
                    WHERE x.path = i.name OR x.path GLOB '*/' || i.name)
ON CONFLICT (scope_id, repo, number, path) DO NOTHING;

-- Merged PR rows no snapshot covers (no files). A row without a recorded default branch
-- counts when it merged into `main` or `master`.
INSERT INTO delivery_merges (scope_id, project_id, repo, number, title, merge_sha, merged_at,
                             merged_by_kind, is_release, is_revert)
SELECT p.scope_id, p.project_id, p.repo, p.number, COALESCE(p.title, ''), p.merge_commit_sha,
       p.merged_at,
       CASE
           WHEN EXISTS (SELECT 1 FROM temp.delivery_merges_auto x
                         WHERE x.scope_id = p.scope_id AND x.repo = p.repo
                           AND x.number = p.number)
               THEN 'auto'
           WHEN EXISTS (SELECT 1 FROM task_events e
                         WHERE e.scope_id = p.scope_id AND e.kind = 'merged_from_ui'
                           AND e.task_id = p.task_id
                           AND json_extract(e.payload, '$.number') = p.number)
               THEN 'ui'
           ELSE 'forge'
       END,
       COALESCE(p.head_ref, '') GLOB 'release-plz-*',
       (COALESCE(p.title, '') GLOB 'Revert "*' OR COALESCE(p.title, '') GLOB 'revert:*'
        OR COALESCE(p.title, '') GLOB 'revert!:*' OR COALESCE(p.title, '') GLOB 'revert(?*):*'
        OR COALESCE(p.title, '') GLOB 'revert(?*)!:*')
  FROM task_prs p
 WHERE p.state = 'merged' AND p.number IS NOT NULL AND p.merged_at IS NOT NULL
   AND (p.base_ref = p.default_branch
        OR (p.default_branch IS NULL AND p.base_ref IN ('main', 'master')))
ON CONFLICT (scope_id, repo, number) DO NOTHING;

-- Fix-forwards: a non-revert, non-release merge titled `fix…` credits the most recent
-- earlier merge (by merged_at, then number) of its repo, at most seven days before it, that
-- shares a counted file.
UPDATE delivery_merges
   SET followup_of_number = (
           SELECT m.number FROM delivery_merges m
            WHERE m.scope_id = delivery_merges.scope_id AND m.repo = delivery_merges.repo
              AND m.is_release = 0 AND m.number <> delivery_merges.number
              AND (m.merged_at < delivery_merges.merged_at
                   OR (m.merged_at = delivery_merges.merged_at
                       AND m.number < delivery_merges.number))
              AND m.merged_at >= strftime('%Y-%m-%dT%H:%M:%f000Z', delivery_merges.merged_at,
                                          '-7 days')
              AND EXISTS (SELECT 1 FROM delivery_merge_files a
                            JOIN delivery_merge_files b
                              ON b.scope_id = a.scope_id AND b.repo = a.repo
                             AND b.path = a.path
                           WHERE a.scope_id = m.scope_id AND a.repo = m.repo
                             AND a.number = m.number AND b.number = delivery_merges.number)
            ORDER BY m.merged_at DESC, m.number DESC
            LIMIT 1)
 WHERE is_release = 0 AND is_revert = 0 AND lower(substr(title, 1, 3)) = 'fix';
UPDATE delivery_merges SET followup_kind = 'fix_forward' WHERE followup_of_number IS NOT NULL;

DROP TABLE temp.delivery_merges_auto;
