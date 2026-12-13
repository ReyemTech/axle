-- The CI failure episodes behind the process metrics' flakes (see
-- `store::process_metrics::episodes`). Kept in step with
-- migrations/sqlite/202612130432_ci_episodes.sql.
--
-- One row per failure episode of a PR head: `id` and `task_id` are those of the failing
-- observation that started it (a failing CI observation whose head's previous failing or
-- passing one was not failing), `recovered_at` the head's next failing-or-passing
-- transition (a passing observation), NULL while the episode is open. `observe_ci` keeps
-- them in the transaction that records the observation; the rollup reconcile and an
-- archive import recompute them (`RollupDomain::CiEpisodes`).
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy. It references no table (derived; a purge deletes it first).
-- The backfill binds each scope in turn and computes the rows exactly as the store's full
-- rebuild does.

SET LOCAL lock_timeout = '5s';

CREATE TABLE ci_episodes (
    scope_id     uuid NOT NULL DEFAULT axl_current_scope(),
    id           uuid NOT NULL,
    task_id      uuid NOT NULL,
    repo         text NOT NULL,
    pr_number    bigint NOT NULL,
    head_sha     text NOT NULL,
    started_at   timestamptz NOT NULL,
    recovered_at timestamptz,
    PRIMARY KEY (scope_id, id)
);
CREATE INDEX ci_episodes_started ON ci_episodes (scope_id, started_at);
CREATE INDEX ci_episodes_recovered ON ci_episodes (scope_id, recovered_at);
CREATE INDEX ci_episodes_head ON ci_episodes (scope_id, repo, pr_number, head_sha);

ALTER TABLE ci_episodes ENABLE ROW LEVEL SECURITY;
ALTER TABLE ci_episodes FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON ci_episodes
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        WITH timeline AS (
            SELECT o.id, o.task_id, o.repo, o.pr_number, o.head_sha, o.observed_at,
                   o.ci_state,
                   LAG(o.ci_state) OVER (
                       PARTITION BY o.repo, o.pr_number, o.head_sha
                       ORDER BY o.observed_at, o.id
                   ) AS previous
              FROM process_observations o
             WHERE o.scope_id = s AND o.kind = 'ci' AND o.ci_state IN ('failing', 'passing')
        ), transitions AS (
            SELECT id, task_id, repo, pr_number, head_sha, observed_at, ci_state,
                   LEAD(observed_at) OVER (
                       PARTITION BY repo, pr_number, head_sha ORDER BY observed_at, id
                   ) AS next_at
              FROM timeline WHERE ci_state IS DISTINCT FROM previous
        )
        INSERT INTO ci_episodes (scope_id, id, task_id, repo, pr_number, head_sha, started_at,
                                 recovered_at)
        SELECT s, id, task_id, repo, pr_number, head_sha, observed_at, next_at
          FROM transitions WHERE ci_state = 'failing';
        INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
        VALUES (s, 'ci_episodes', 1,
                (SELECT MAX(o.observed_at) FROM process_observations o
                  WHERE o.scope_id = s AND o.kind = 'ci'), now());
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
