-- The CI failure episodes behind the process metrics' flakes (see
-- `store::process_metrics::episodes`). Kept in step with
-- migrations/postgres/202612130432_ci_episodes.sql.
--
-- One row per failure episode of a PR head: `id` and `task_id` are those of the failing
-- observation that started it (a failing CI observation whose head's previous failing or
-- passing one was not failing), `recovered_at` the head's next failing-or-passing
-- transition (a passing observation), NULL while the episode is open. `observe_ci` keeps
-- them in the transaction that records the observation; the rollup reconcile and an
-- archive import recompute them (`RollupDomain::CiEpisodes`).
--
-- The backfill computes them exactly as the store's full rebuild does.

CREATE TABLE ci_episodes (
    scope_id     TEXT NOT NULL DEFAULT '',
    id           TEXT NOT NULL,
    task_id      TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pr_number    INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    started_at   TEXT NOT NULL,
    recovered_at TEXT,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX ci_episodes_started ON ci_episodes (scope_id, started_at);
CREATE INDEX ci_episodes_recovered ON ci_episodes (scope_id, recovered_at);
CREATE INDEX ci_episodes_head ON ci_episodes (scope_id, repo, pr_number, head_sha);

CREATE TRIGGER ci_episodes_scope_required BEFORE INSERT ON ci_episodes WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER ci_episodes_scope_fixed BEFORE UPDATE OF scope_id ON ci_episodes WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

WITH timeline AS (
    SELECT o.scope_id, o.id, o.task_id, o.repo, o.pr_number, o.head_sha, o.observed_at,
           o.ci_state,
           LAG(o.ci_state) OVER (
               PARTITION BY o.scope_id, o.repo, o.pr_number, o.head_sha
               ORDER BY o.observed_at, o.id
           ) AS previous
      FROM process_observations o
     WHERE o.kind = 'ci' AND o.ci_state IN ('failing', 'passing')
), transitions AS (
    SELECT scope_id, id, task_id, repo, pr_number, head_sha, observed_at, ci_state,
           LEAD(observed_at) OVER (
               PARTITION BY scope_id, repo, pr_number, head_sha ORDER BY observed_at, id
           ) AS next_at
      FROM timeline WHERE ci_state IS DISTINCT FROM previous
)
INSERT INTO ci_episodes (scope_id, id, task_id, repo, pr_number, head_sha, started_at,
                         recovered_at)
SELECT scope_id, id, task_id, repo, pr_number, head_sha, observed_at, next_at
  FROM transitions WHERE ci_state = 'failing';

INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
SELECT s.id, 'ci_episodes', 1,
       (SELECT MAX(o.observed_at) FROM process_observations o
         WHERE o.scope_id = s.id AND o.kind = 'ci'),
       strftime('%Y-%m-%dT%H:%M:%f000Z', 'now')
  FROM scopes s;
