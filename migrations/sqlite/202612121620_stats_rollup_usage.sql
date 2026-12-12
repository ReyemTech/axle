-- The usage rollup (see `store::rollup`). Kept in step with
-- migrations/postgres/202612121620_stats_rollup_usage.sql.
--
-- `usage_rollup`: one row per (UTC hour, session, model, billing, task) with the record's
-- agent, project and harness copied, and additive measures: token and cost sums already
-- divided by the allocation's `parts`, and per-allocation / lead-allocation request and
-- unpriced counts. `cell_key` is the Rust `UsageCell::key` text; writers add deltas to it in
-- the transaction that changes the raw rows.
-- `rollup_state`: per domain, the cell format version and the reconcile cursor.
--
-- The backfill below computes every cell from the raw rows, exactly as the store's rebuild
-- does (`tests/store_rollup.rs` pins the key text and the sums).

CREATE TABLE usage_rollup (
    scope_id        TEXT NOT NULL DEFAULT '',
    cell_key        TEXT NOT NULL,
    bucket          TEXT NOT NULL,
    session_id      TEXT NOT NULL,
    model           TEXT NOT NULL,
    billing         TEXT NOT NULL,
    task_id         TEXT,
    agent_id        TEXT NOT NULL,
    project_id      TEXT,
    harness         TEXT NOT NULL,
    input           REAL NOT NULL DEFAULT 0,
    output          REAL NOT NULL DEFAULT 0,
    cache_write     REAL NOT NULL DEFAULT 0,
    cache_read      REAL NOT NULL DEFAULT 0,
    cost_micros     REAL NOT NULL DEFAULT 0,
    alloc_requests  INTEGER NOT NULL DEFAULT 0,
    lead_requests   INTEGER NOT NULL DEFAULT 0,
    alloc_unpriced  INTEGER NOT NULL DEFAULT 0,
    lead_unpriced   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, cell_key)
);
CREATE INDEX usage_rollup_bucket ON usage_rollup (scope_id, bucket);

CREATE TRIGGER usage_rollup_scope_required BEFORE INSERT ON usage_rollup WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER usage_rollup_scope_fixed BEFORE UPDATE OF scope_id ON usage_rollup WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE rollup_state (
    scope_id    TEXT NOT NULL DEFAULT '',
    domain      TEXT NOT NULL,
    version     INTEGER NOT NULL,
    cursor      TEXT,
    rebuilt_at  TEXT NOT NULL,
    PRIMARY KEY (scope_id, domain)
);

CREATE TRIGGER rollup_state_scope_required BEFORE INSERT ON rollup_state WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER rollup_state_scope_fixed BEFORE UPDATE OF scope_id ON rollup_state WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

-- The reconcile finds the hours that received rows since its cursor.
CREATE INDEX usage_received ON usage_records (scope_id, received_at);

INSERT INTO usage_rollup (scope_id, cell_key, bucket, session_id, model, billing, task_id,
                          agent_id, project_id, harness, input, output, cache_write,
                          cache_read, cost_micros, alloc_requests, lead_requests,
                          alloc_unpriced, lead_unpriced)
SELECT x.scope_id,
       x.bucket || '|' || x.session_id || '|' || COALESCE(x.task_id, '-') || '|' || x.agent_id
           || '|' || COALESCE(x.project_id, '-') || '|' || x.billing || '|'
           || length(x.harness) || ':' || x.harness || '|' || x.model,
       x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id, x.project_id,
       x.harness,
       SUM(x.input_tokens * 1.0 / x.parts), SUM(x.output_tokens * 1.0 / x.parts),
       SUM(x.cache_write * 1.0 / x.parts), SUM(x.cache_read_tokens * 1.0 / x.parts),
       COALESCE(SUM(x.cost_micros * 1.0 / x.parts), 0.0),
       COUNT(*), SUM(x.lead),
       SUM(CASE WHEN x.cost_micros IS NULL THEN 1 ELSE 0 END),
       SUM(CASE WHEN x.cost_micros IS NULL THEN x.lead ELSE 0 END)
  FROM (SELECT r.scope_id, substr(r.occurred_at, 1, 13) AS bucket, r.session_id, r.model,
               r.billing, a.task_id, r.agent_id, r.project_id, r.harness, r.input_tokens,
               r.output_tokens, r.cache_write_5m_tokens + r.cache_write_1h_tokens AS cache_write,
               r.cache_read_tokens, r.cost_micros, a.parts,
               CASE WHEN ROW_NUMBER() OVER (PARTITION BY a.scope_id, a.usage_id
                                            ORDER BY COALESCE(a.task_id, '')) = 1
                    THEN 1 ELSE 0 END AS lead
          FROM usage_records r
          JOIN usage_allocations a ON a.scope_id = r.scope_id AND a.usage_id = r.id) x
 GROUP BY x.scope_id, x.bucket, x.session_id, x.model, x.billing, x.task_id, x.agent_id,
          x.project_id, x.harness;

INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
SELECT s.id, 'usage', 1,
       (SELECT MAX(r.received_at) FROM usage_records r WHERE r.scope_id = s.id),
       strftime('%Y-%m-%dT%H:%M:%f000Z', 'now')
  FROM scopes s;
