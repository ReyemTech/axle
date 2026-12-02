-- PR file reservations per PR (docs/superpowers/specs/2026-12-02-pr-stacks-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202612021821_pr_reservations.sql.
--
-- A task's `pr` reservations were the files of its one PR. With a stack, each open PR
-- reserves its own files: `pr_repo` and `pr_number` name the PR (`''` and 0 for `declared`
-- rows), and are part of the key, so two PRs of a task may reserve the same glob and merging
-- one ends only its own. Existing `pr` rows belong to the PR the task's last `pr_paths` event
-- recorded them for (the stack's current PR when they were written, not the last linked);
-- rows with no such event or PR were not live and are dropped.
-- Nothing references `file_reservations`, so the rebuild runs inside the transaction.
CREATE TABLE file_reservations_new (
    task_id      TEXT NOT NULL REFERENCES tasks(id),
    source       TEXT NOT NULL CHECK (source IN ('declared', 'pr')),
    glob         TEXT NOT NULL,
    agent_id     TEXT REFERENCES agents(id),
    declared_at  TEXT NOT NULL,
    pr_repo      TEXT NOT NULL DEFAULT '',
    pr_number    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (task_id, source, pr_repo, pr_number, glob)
);

INSERT INTO file_reservations_new (task_id, source, glob, agent_id, declared_at)
SELECT task_id, source, glob, agent_id, declared_at
  FROM file_reservations WHERE source = 'declared';

INSERT INTO file_reservations_new
       (task_id, source, glob, agent_id, declared_at, pr_repo, pr_number)
SELECT r.task_id, 'pr', r.glob, r.agent_id, r.declared_at, p.repo, p.number
  FROM file_reservations r
  JOIN task_prs p ON p.task_id = r.task_id
 WHERE r.source = 'pr'
   AND p.url = (SELECT q.url FROM task_prs q
                 WHERE q.task_id = r.task_id
                   AND q.number = (SELECT json_extract(e.payload, '$.number') FROM task_events e
                                    WHERE e.task_id = r.task_id AND e.kind = 'pr_paths'
                                    ORDER BY e.created_at DESC, e.id DESC
                                    LIMIT 1)
                 ORDER BY q.url
                 LIMIT 1);

DROP TABLE file_reservations;
ALTER TABLE file_reservations_new RENAME TO file_reservations;
