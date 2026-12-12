-- The usage rollup (see `store::rollup`). Kept in step with
-- migrations/sqlite/202612121620_stats_rollup_usage.sql.
--
-- `usage_rollup`: one row per (UTC hour, session, model, billing, task) with the record's
-- agent, project and harness copied, and additive measures: token and cost sums already
-- divided by the allocation's `parts`, and per-allocation / lead-allocation request and
-- unpriced counts. `cell_key` is the Rust `UsageCell::key` text; writers add deltas to it in
-- the transaction that changes the raw rows.
-- `rollup_state`: per domain, the cell format version and the reconcile cursor.
--
-- Both are scoped: `scope_id` defaults to the bound scope, row-level security is enabled and
-- forced under the `axl_scope` policy. Neither references another table (a rollup is
-- derived; a purge deletes it first). The backfill binds each scope in turn and computes
-- every cell from the raw rows, exactly as the store's rebuild does.
--
-- Plain `CREATE INDEX` (a SHARE lock while it builds), before the server serves;
-- `lock_timeout` turns a wait behind a long writer into an error instead of a queue.

SET LOCAL lock_timeout = '5s';
-- The backfill joins every record to its allocations: a hash join, whatever the statistics
-- say (a nested loop would be quadratic in the rows on a database never analysed).
SET LOCAL enable_nestloop = off;

CREATE TABLE usage_rollup (
    scope_id        uuid NOT NULL DEFAULT axl_current_scope(),
    cell_key        text NOT NULL,
    bucket          text NOT NULL,
    session_id      uuid NOT NULL,
    model           text NOT NULL,
    billing         text NOT NULL,
    task_id         uuid,
    agent_id        uuid NOT NULL,
    project_id      uuid,
    harness         text NOT NULL,
    input           float8 NOT NULL DEFAULT 0,
    output          float8 NOT NULL DEFAULT 0,
    cache_write     float8 NOT NULL DEFAULT 0,
    cache_read      float8 NOT NULL DEFAULT 0,
    cost_micros     float8 NOT NULL DEFAULT 0,
    alloc_requests  bigint NOT NULL DEFAULT 0,
    lead_requests   bigint NOT NULL DEFAULT 0,
    alloc_unpriced  bigint NOT NULL DEFAULT 0,
    lead_unpriced   bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, cell_key)
);
CREATE INDEX usage_rollup_bucket ON usage_rollup (scope_id, bucket);

ALTER TABLE usage_rollup ENABLE ROW LEVEL SECURITY;
ALTER TABLE usage_rollup FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON usage_rollup
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE rollup_state (
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    domain      text NOT NULL,
    version     bigint NOT NULL,
    cursor      timestamptz,
    rebuilt_at  timestamptz NOT NULL,
    PRIMARY KEY (scope_id, domain)
);

ALTER TABLE rollup_state ENABLE ROW LEVEL SECURITY;
ALTER TABLE rollup_state FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON rollup_state
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

-- The reconcile finds the hours that received rows since its cursor.
CREATE INDEX usage_received ON usage_records (scope_id, received_at);

DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        INSERT INTO usage_rollup (scope_id, cell_key, bucket, session_id, model, billing,
                                  task_id, agent_id, project_id, harness, input, output,
                                  cache_write, cache_read, cost_micros, alloc_requests,
                                  lead_requests, alloc_unpriced, lead_unpriced)
        SELECT s,
               x.bucket || '|' || x.session_id::text || '|' || COALESCE(x.task_id::text, '-')
                   || '|' || x.agent_id::text || '|' || COALESCE(x.project_id::text, '-')
                   || '|' || x.billing || '|' || length(x.harness)::text || ':' || x.harness
                   || '|' || x.model,
               x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id,
               x.project_id, x.harness,
               SUM(x.input_tokens::float8 / x.parts), SUM(x.output_tokens::float8 / x.parts),
               SUM(x.cache_write::float8 / x.parts), SUM(x.cache_read_tokens::float8 / x.parts),
               COALESCE(SUM(x.cost_micros::float8 / x.parts), 0),
               COUNT(*), SUM(x.lead),
               SUM(CASE WHEN x.cost_micros IS NULL THEN 1 ELSE 0 END),
               SUM(CASE WHEN x.cost_micros IS NULL THEN x.lead ELSE 0 END)
          FROM (SELECT to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24') AS bucket,
                       r.session_id, r.model, r.billing, a.task_id, r.agent_id, r.project_id,
                       r.harness, r.input_tokens, r.output_tokens,
                       r.cache_write_5m_tokens + r.cache_write_1h_tokens AS cache_write,
                       r.cache_read_tokens, r.cost_micros, a.parts,
                       CASE WHEN ROW_NUMBER() OVER (
                                PARTITION BY a.usage_id
                                ORDER BY COALESCE(a.task_id::text, '') COLLATE "C") = 1
                            THEN 1 ELSE 0 END AS lead
                  FROM usage_records r
                  JOIN usage_allocations a ON a.scope_id = r.scope_id AND a.usage_id = r.id
                 WHERE r.scope_id = s) x
         GROUP BY x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id,
                  x.project_id, x.harness;
        INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
        VALUES (s, 'usage', 1,
                (SELECT MAX(r.received_at) FROM usage_records r WHERE r.scope_id = s), now());
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
