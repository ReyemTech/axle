# Stats rollups: the analytics pages read pre-aggregates, not every raw row

Status: approved (owner, 2026-12-12; parent task axl-39925827). Built in phases P0–P4;
[the plan](../plans/2026-12-12-stats-rollups.md) tracks them. P0 (#331) is merged; P1 (#337)
builds the framework and the first rollup, `usage_rollup`. This document covers the whole
layer; the later phases refine their own sections when they are built.

## Why

The analytics reads scan raw history on every page view. Their cost grows with the
history a server keeps, not with what the page shows. Measured on the P0 benchmark (1M usage
records over 400 days, 50k tasks, 200k engine observations; `tests/bench_stats.rs`, dev
profile):

| Read | SQLite | Postgres |
|---|---:|---:|
| Usage page, its 4 sums one after another | 7,484 ms | 11,934 ms |
| Usage page, the 4 sums at once (P0) | 5,696 ms | 1,886 ms |
| 53-week usage heatmap (one of the 4) | 5,860 ms | 2,458 ms |
| `process_metrics` over 30 days (`/ui/metrics`) | 1,957 ms | 302 ms |
| Top-bar pulse, every session then filtered | 91 ms | 41 ms |

Two findings came with the numbers:

- **The generic-plan trap.** On Postgres the same four usage statements took 11.9 s run in a
  row against ~2.9 s timed one by one. After five executions of a prepared statement
  Postgres may switch to a generic plan, and the catch-all `($n IS NULL OR col = $n)`
  filters make that plan scan everything. New SQL builds its `WHERE` from the filters that
  are set.
- **The pulse reads every session ever kept** to count the live ones.

## Inventory: the right tool for each read

| Read | Where | Tool | Phase |
|---|---|---|---|
| Usage page: Total, breakdown, Day/Hour, 53-week heatmap | `ui/usage.rs` | rollup (`usage_rollup`), the sums run at once | P0, P1 |
| Autonomy API budget: today's API spend, by model when unpriced | `service/autonomy` | rollup (`usage_rollup`) | P1 |
| `/v1/usage` summaries | `http/v1.rs` | rollup, through the same `usage_summary` | P1 |
| Top-bar pulse and Home's live sessions | `ui/views.rs`, `ui/home.rs` | narrower query plus an index (`list_live_sessions`) | P0 |
| Engine Health: observation tally, latest per repo, snapshot counts | `service/engine_health.rs` | indexes (covering, partial) | P0 |
| `/ui/metrics` process metrics: stage durations, claims, review rounds | `store/process_metrics` | rollup (`task_flow`) | P2 |
| Remaining scans the benches find (task lists by window, wake log, events) | various | indexes | P3 |
| Delivery stats (stage throughput, release cadence) | delivery views | rollup or index, per read | P4 |
| Single-task reads, lists already bounded by `LIMIT`, admin pages | — | leave alone | — |

A read gets a rollup only when it aggregates an unbounded history at view time. A read that
selects a bounded slice gets an index, and a read that is already cheap stays as it is.

## Why per-domain rollup tables on one framework

- **Not a generic stats table** (one `(metric, dims json, value)` table). Typed dimensions
  keep joins to `agents` and `projects` and their indexes; JSON dimensions would need
  per-backend JSON operators in every read and could not be indexed the same way on both
  backends.
- **Not a Postgres materialized view.** SQLite has none, and both backends must behave the
  same. A materialized view is stale between refreshes, and refreshing it rereads all
  history; `REFRESH … CONCURRENTLY` needs a unique index and is still a full recompute.
  Row-level security does not apply to materialized views, so the scope isolation would have
  to be rebuilt on top of them.
- **Tables kept by their writers** are exact at commit (no staleness), scoped like every
  other table (`scope_id`, triggers on SQLite, forced RLS on Postgres), and cost one upsert
  per touched cell per write.
- **One framework** so each domain only defines its grain, measures and the SQL that
  recomputes a cell. Locking, range splitting, rebuild, reconcile, CLI, archive and purge
  are shared.

## The framework (`src/store/rollup.rs`, `<backend>/rollup.rs`)

- **Cells.** One row per cell. A cell is a UTC hour (`bucket`, text `YYYY-MM-DDTHH`, computed
  in Rust or by the same formula in SQL) plus typed dimensions. Its `cell_key` (text, built in
  Rust) is unique per scope: `UNIQUE (scope_id, cell_key)`. The free-text dimensions come last
  in the key, length-prefixed where needed, so two cells never share a key.
- **Measures are additive only:** sums and counts. Never min, max or distinct counts, so any
  change is a delta that can be added and subtracted.
- **`apply_deltas`.** A writer computes the cells its change touches (`UsageFacts::deltas`,
  `change_from` for an update), merges them per cell, drops zero changes, sorts by
  `cell_key`, then runs `INSERT … ON CONFLICT (scope_id, cell_key) DO UPDATE SET m = m +
  excluded.m` for each, inside its own transaction. Sorting means two writers never lock
  each other's cells in opposite orders.
- **`ROLLUP_LOCK`** (Postgres, one advisory class per domain, keyed by scope like
  `MERGE_LOCK`). A writer takes it shared right after `MERGE_LOCK` and before any row lock. A
  rebuild takes it exclusive, so a rebuild never reads raw rows whose deltas are not yet
  applied, and never overwrites a delta applied after its read. An archive import already
  holds `MERGE_LOCK` exclusively and takes the rollup lock after it. SQLite's single writer
  (`BEGIN IMMEDIATE`) needs no lock.
- **`split_range(from, to)`** turns a read range into the whole buckets inside it, read from
  the rollup, and at most two partial hours at its edges, read from the raw rows. The parts
  are `UNION ALL`ed with the same columns and summed per key, so any range reads exactly
  like the raw query.
- **`rollup_state (scope_id, domain, version, cursor, rebuilt_at)`.** `version` is the
  domain's cell format; `cursor` is the newest raw `received_at` that a rebuild has covered.
- **Rebuild** (`Store::rebuild_rollup(domain, since, now)`). This is idempotent. With
  `since`, it recomputes every bucket that holds a raw row received at or after `since`. With
  none, it recomputes the whole rollup. Either way it stores the cursor. It runs in one
  transaction holding the rollup lock exclusively.
- **Leader reconciler** (`service::stats`, started in `spawn_leader_tasks` under the leader's
  term). It runs at start and every 10 minutes. Each domain reconciles from its cursor minus
  15 minutes; that margin covers writes stamped before the cursor that committed after it. A
  missing state, or one of an older version, triggers a full rebuild. The writers keep the
  rollup exact; the reconciler is the safety net for rows written outside them.
- **`axl stats rebuild [--domain usage] [--since DATE]`** runs a rebuild by hand, against the
  database's own scope (`DATABASE_URL`), like `axl usage reprice`.
- **Archive and purge.** The rollup tables are `Decision::Rebuilt` in the archive catalogue,
  so they are never exported. An import, merges included (`axl move`), rebuilds in its own
  transaction. The scope purge deletes them first (`PURGE_ORDER`); they reference nothing and
  nothing references them.
- **Reads build their `WHERE` dynamically**, with only the filters that are set: Postgres
  `QueryBuilder`, SQLite a numbered-parameter builder whose scope is always `?1` (as
  `sqlite_scope_lint` requires).

## `usage_rollup` (P1, as built)

**Grain:** (hour, session, model, billing, task or NULL). Copied from the record: `agent_id`,
`project_id`, `harness`. They are also part of `cell_key`, so a cell can never mix two agents,
projects or harnesses (deviation from the design, which had them as copied columns only).

**Measures:**

- `input`, `output`, `cache_write`, `cache_read`, `cost_micros`: each sum already divided by
  the allocation's `parts`.
- `alloc_requests`, `alloc_unpriced`: per allocation row. `alloc_unpriced` was added to the
  design, because grouping by task needs the unpriced count of every allocation, not only
  the lead one.
- `lead_requests`, `lead_unpriced`: once per record, on its lead allocation (the one with the
  lowest `COALESCE(task_id, '')` text).
- No stored `est_cost_micros`: billing is in the grain, so the estimated cost is the cost of
  the non-`api` cells (deviation).

**Which count a read uses.** It uses `alloc_*` when the key is the task, or the filter names
one task. A record has at most one allocation per task, so these count each record once. Any
other read uses `lead_*`, which counts each record once across its split. A
task-and-subtasks filter can count a record once across several tasks, which cells cannot
express. It reads the raw rows (`usage_summary_raw`, the old query, kept as a public store
method and as the reference in tests).

**Read-time resolution.** Merged projects and agents (`COALESCE(merged_into, id)`) and hosts
(`agents.host`) are joined at read time from the small tables. A merge or a host rename never
rewrites cells.

**Writers.**

- `insert_usage` adds a new record's cells.
- A merge (same key, same token: `GREATEST` counts and a reprice) locks and reads the record
  first, then adds the difference.
- On Postgres a plain insert that loses a race for the same key (`ON CONFLICT DO NOTHING`)
  retries as a merge, so the old values are always known.
- `set_usage_costs` adds the cost difference and the change in unpriced counts.

**Migration** `202612121620_stats_rollup_usage` (both directories):

- creates the tables;
- adds `usage_records (scope_id, received_at)` for the reconciler;
- backfills every scope (a `set_config` loop on Postgres) with the same SQL as the rebuild;
- seeds `rollup_state` (version 1, cursor = newest `received_at`).

## Correctness

`rollup_matches_raw!` (`tests/common/rollup.rs`) compares `usage_summary` with
`usage_summary_raw` for every `UsageGroup` under a list of filters: counts exactly, sums to
1e-6. The filters cover:

- ranges: open, closed, aligned, unaligned, inside one hour, empty;
- project, agents, harness, host, model, billing;
- no task, one task, task and subtasks;
- combinations of the above.

`tests/store_rollup.rs` runs it on both backends:

- after random inserts across hours, sessions, models and billing, with split allocations and
  unpriced records;
- after merges, a reprice to no price and back, full and partial rebuilds, and the repair of
  a damaged rollup;
- after agent and project merges and a host rename;
- under 8 concurrent writers (two racing on the same keys) and 3 rebuilds: no deadlock;
- on the migration's backfill: migrate to just before it, seed raw rows, migrate the rest;
  the backfill equals raw and equals a rebuild;
- across scopes (isolation, and the purge, on Postgres).

A rebuild leaves the writers' cells byte-identical, which pins the Rust `cell_key` to the SQL
key.

## Performance targets and results

Targets: the usage page under 300 ms and the API budget under 20 ms at 1M records. The bench
asserts them on Postgres in every build and on both backends in release builds. A dev build
runs SQLite's C code unoptimised.

P1 results (`AXL_BENCH_SCALE=1`, dev profile, best of 5; the seed has five sessions working at
a time; "raw" is the read before the rollup):

| Read | SQLite raw → rollup | Postgres raw → rollup |
|---|---|---|
| Usage page, 4 sums at once | 5,181 → 381 ms | 1,974 → 135 ms |
| 53-week heatmap | 6,206 → 368 ms | 1,953 → 144 ms |
| 7 days, Total | 884 → 4.7 ms | 118 → 2.3 ms |
| API budget (Total + Model, `billing = api`) | 1,239 → 1.3 ms | 3.1 → 2.0 ms |
| Full rebuild of 1M records | 16.9 s | 8.0 s |

The 53-week heatmap now dominates the page: it reads about 180k hourly cells.

## The nested-loop finding

A full rebuild joins every record to its allocations. Without table statistics the Postgres
planner believed both tables were nearly empty and chose a nested loop, which was quadratic
in the rows: 34 s for 50k records, and still running after 29 minutes at 1M. That happens
right after an import, or on a database that was never analysed. Full rebuilds and the
migration's backfill therefore run with `SET LOCAL enable_nestloop = off` (scoped to their
transaction); 1M records rebuild in 8 s. Per-bucket rebuilds touch a few rows and keep the
default planner.

## Later phases

- **P2: `task_flow`.** A rollup of task flow on the same framework for `/ui/metrics`:
  - per day and project, the stage durations it now recomputes from `tasks`,
    `task_events` and `task_stages` on every view;
  - claim activity and review rounds.
  It also replaces the catch-all filters of `process_metrics`. The grain and measures are
  fixed in its PR, with a `rollup_matches_raw`-style harness against the current queries.
- **P3: indexes.** The reads the benches still show scanning, and that a bounded index range
  serves better than a rollup (task lists by window, the wake log, event reads). Each one
  comes with an EXPLAIN and a bench line.
- **P4: delivery.** Delivery stats (stage throughput, release cadence): a rollup or an index
  per read, chosen by the same rule.
- **Day buckets (axl-6fd3d696).** A wide range still reads hourly cells: 53 weeks is about
  180k rows. A day-bucket level (a second grain, or a day table kept by the same deltas) would
  cut the heatmap by about 24×. This is a follow-up once P1's numbers are in production.
