# Stats rollups — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** the analytics pages (usage, `/ui/metrics`, Engine Health, the top bar, delivery)
read pre-aggregates or bounded index ranges, never the whole raw history. Each phase is
measured on `tests/bench_stats.rs`.

**Spec:** `docs/superpowers/specs/2026-12-12-stats-rollups-design.md`.

**Task:** axl-39925827 (parent). Every phase below is its own Axle subtask and PR, with the
subtask's short id in the branch name.

## Global constraints

- **Store changes** go in both backends with `store_matrix!` tests. Each new method also gets
  its delegates in both `mod.rs`, the timed delegate in `store/metered.rs`, and
  `tests/common/pausing_store.rs`.
- **Migrations** are named `YYYYMMDDHHMM_name.sql` (UTC), with the same file in
  `migrations/sqlite/` and `migrations/postgres/`. A new scoped table carries:
  - `scope_id`;
  - on SQLite, its two scope triggers;
  - on Postgres, forced RLS with the `axl_scope` policy;
  - an entry in `PURGE_ORDER` and a `Decision` in the archive catalogue.
- **Time is computed in Rust** and passed in. Rollup buckets are UTC hours.
- **No catch-all `($n IS NULL OR …)` filters** in new SQL: build the `WHERE` from the filters
  that are set, and confirm the plan with EXPLAIN on the bench database.
- **A rollup ships with its equivalence harness** (`rollup_matches_raw!` or its domain's
  equivalent) against the raw query, kept as the reference.
- **Docs in the same PR:** `docs/architecture.md` (stats rollups), `docs/cli.md` for CLI
  changes, `docs/configuration.md` if anything becomes configurable.
- **Commits:** conventional, `perf:` for these changes.

## Merge order

| # | Phase | Task | PR | Depends on | Status |
|---|---|---|---|---|---|
| P0 | Quick wins and the benchmark baseline | axl-1f294e98 | #331 | — | merged |
| P1 | Rollup framework and `usage_rollup` | axl-dd98ba47 | #337 | P0 | in review |
| P2 | `task_flow` rollup for `/ui/metrics` | axl-534b9b47 | — | P1 | built |
| P3 | Observation indexes for the remaining scans | axl-5b04c02e | — | P0 | built |
| P4 | Delivery rollup (relates to axl-2970c7ec) | axl-13b7af98 | — | P1 | planned |
| — | Day buckets for wide ranges | axl-6fd3d696 | — | P1 | follow-up |

P2 and P4 both touch `src/store/rollup.rs`, the backends' `rollup.rs` and `src/service/stats.rs`.
They land in that order, rebasing only the head of the queue. P3 touches no rollup file and
can land in any order after P0.

## P0: quick wins and baseline (axl-1f294e98, merged as #331)

**Paths:** `src/ui/usage.rs`, `src/ui/views.rs`, `src/ui/home.rs`,
`src/store/{mod,metered}.rs`, `src/store/{sqlite,postgres}/{agents,mod}.rs`,
`migrations/*/202612121544_stats_indexes.sql`, `tests/common/bench.rs`, `tests/bench_stats.rs`,
`tests/store_identity.rs`.

- [x] Run the usage page's four sums concurrently (`tokio::try_join!`).
- [x] `list_live_sessions(since)` for the pulse and Home; index `sessions (scope_id,
      last_heartbeat_at)`.
- [x] Engine Health indexes:
  - a covering index for the observation tally, replacing `engine_observations_finished`;
  - a partial index (`number = 0`) for the latest observation per repo;
  - `pr_snapshots` grouped by repo, with `state`.
- [x] Seeding helpers and the `#[ignore]` benches (`AXL_BENCH_SCALE`).
- [x] Tests:
  - `list_live_sessions_is_the_heartbeat_filter`;
  - `migrations`, `ui`, `ui_usage` and `query_count`, on both backends.

## P1: rollup framework and `usage_rollup` (axl-dd98ba47, #337)

**Paths:**

- `src/store/rollup.rs`, `src/store/{sqlite,postgres}/{rollup,usage,archive,mod}.rs`,
  `src/store/{mod,metered,scopes,archive}.rs`;
- `src/service/stats.rs`, `src/http/mod.rs` (`spawn_leader_tasks`), `src/main.rs`
  (`axl stats rebuild`);
- `migrations/*/202612121620_stats_rollup_usage.sql`;
- `tests/common/{rollup,bench,mod,pausing_store}.rs`, `tests/store_rollup.rs`,
  `tests/bench_stats.rs`;
- `docs/architecture.md`, `docs/cli.md`.

- [x] Framework:
  - cells, `cell_key`, `split_range`;
  - `apply_deltas` sorted by key;
  - the Postgres rollup lock (writers shared, rebuilds exclusive);
  - `rollup_state`, `rebuild_rollup`.
- [x] `usage_rollup`:
  - grain and measures (`alloc_*`, `lead_*`);
  - deltas in `insert_usage`, including merges and the race retry on Postgres, and in
    `set_usage_costs`.
- [x] `usage_summary` through the rollup with raw edges, and a dynamic `WHERE`.
      `usage_summary_raw` keeps the raw query, used for the task-and-subtasks filter and as
      the reference.
- [x] Leader reconciler (start, then every 10 minutes from the cursor minus 15 minutes).
      `axl stats rebuild`. The archive import rebuilds. The rollups are never exported and
      are purged first.
- [x] Migration, with the backfill (`enable_nestloop = off` on Postgres) and the
      `usage_records (scope_id, received_at)` index.
- [x] Tests:
  - `tests/store_rollup.rs`, with `rollup_matches_raw!` after writes, merges, reprices and
    rebuilds;
  - merges and host renames resolved when read;
  - concurrent writers plus rebuilds;
  - the migration backfill;
  - scope isolation and purge.
  Suites: `store_archive`, `store_archive_merge`, `store_scope`, `pg_rls`, `store_usage`,
  `ui`, `autonomy_status`, `sqlite_scope_lint`, `cli_move`, all on both backends.
- [x] Bench targets: usage page under 300 ms and API budget under 20 ms. Asserted on Postgres,
      and on both backends in release builds.
- [x] This spec and plan.

## P2: `task_flow` rollup (axl-534b9b47)

**Paths:** `src/store/rollup.rs`, `src/store/{sqlite,postgres}/{rollup,process_metrics,tasks,delivery}.rs`,
`src/store/process_metrics.rs`, `src/service/stats.rs`, a migration in both directories,
`tests/store_rollup.rs` (or `tests/store_task_flow.rs`), `tests/bench_stats.rs`,
`docs/architecture.md`, `docs/process-metrics.md`.

- [x] Fix the grain and measures: per UTC hour, project and stage, the completed spans'
      count and microsecond sum (additive only), counted in the hour the span ends. A
      `task_flow` fact row per task holds the marks; it also serves the raw edges.
- [x] Deltas from the task writers: task events, stage moves, status transitions.
- [x] `process_metrics` reads through the rollup with raw edges; the current queries are kept
      as the reference.
- [x] Migration and backfill. Add the domain to `RollupDomain::ALL` so the reconciler and
      `axl stats rebuild --domain task_flow` cover it.
- [x] Equivalence harness against the current `process_metrics`, concurrency and backfill
      tests, and the bench `process_metrics` line with a target.

## P3: observation indexes for the remaining scans (axl-5b04c02e)

**Paths:** a migration in both directories, the backend files whose queries change, and
`tests/bench_stats.rs`.

- [x] Bench the reads that still scan: `process_reads` in `tests/bench_stats.rs` times each
      process-metrics read on its own (review rounds, CI causes, flakes, refused wakes,
      claim activity) over 30 days, with observations and wake attempts seeded
      (`Seeder::process`). `(scope_id, kind, observed_at)` on `process_observations` already
      existed (`process_observations_window`), so no index was added for it.
- [x] For each, an index (or a narrower query) with an EXPLAIN and a before/after bench line:
  - claim activity: `task_events (scope_id, task_id, created_at)`. On SQLite the Activity
    Events index `task_events_scope_created_id` had displaced the per-task key in its event
    join (`SEARCH e USING INDEX task_events_scope_created_id (scope_id=?)`), a scan of the
    scope's events per claimed task: minutes at full scale.
  - flakes: above 100 ms on both backends (two window passes over every CI observation of
    the window's heads), so every project's moved to fact rows, `ci_episodes`
    (`RollupDomain::CiEpisodes`), kept by `observe_ci`, rebuilt by the reconcile and
    imports, with an equivalence test against the raw query (`tests/store_ci_episodes.rs`)
    and a bench assert. A one-project report keeps the raw query (under 100 ms): a head's
    observations can belong to several projects' tasks.
  - review rounds, CI causes and refused wakes stay on their indexes (under 20 ms).
- [x] Remove the catch-all filters in the touched queries (the episode read is
      every-project only).

## P4: delivery rollup (axl-13b7af98, relates to axl-2970c7ec)

**Paths:** decided by its inventory; expected `src/store/{sqlite,postgres}/delivery.rs`, the
rollup files, a migration, the delivery views, and their tests.

- [ ] Inventory the delivery reads (stage throughput, release cadence) and choose a rollup or
      an index for each, by the spec's rule.
- [ ] Build them on the framework, with the equivalence harness and bench lines.

## Follow-up: day buckets (axl-6fd3d696)

- [ ] Measure the 53-week heatmap in production. If it matters, add a day level (a second
      grain or a day table kept by the same deltas), read for whole days by `split_range`.
