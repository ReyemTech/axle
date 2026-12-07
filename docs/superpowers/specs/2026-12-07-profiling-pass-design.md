# Profiling pass: design

Axle task `axl-d27afaa4`, approved option A: per-query time in the soak reports, plus a few
server gauges, then a measured run and ranked findings. Stacked on the soak re-run
(`axl-c1da5708`).

## Goal

The soak harness says *which calls* are slow (`task_create`, `/v1/turn`, `/v1/wake/result`),
that the Postgres pool sits at its cap, and that SQLite slows down over a 15-minute soak. It
does not say *where the time goes inside the server*. This pass adds that, measures, and
ranks candidate fixes by the share of store time each would remove. It changes no behaviour.

## Server gauges (metrics only)

All on the existing `AXL_METRICS_BIND` listener, documented in `docs/configuration.md`.

| Metric | What | How |
|---|---|---|
| `axl_db_pool_connections{state="in_use"\|"idle"}` | Connections of the runtime pool | `Pool::size()` and `Pool::num_idle()`, read at every scrape (no query) |
| `axl_db_pool_acquire_seconds` | Wait for a pool connection, per checkout | Timed in each backend's `ScopedPool`, the one place that checks connections out (`read`, `snapshot`, `write`). A transaction's `BEGIN` is sent after the timer stops (`Transaction::begin` on the acquired connection, what `Pool::begin_with` does), so the histogram is the pool wait alone, not SQLite's write lock or a Postgres round trip |
| `axl_table_rows{table}` | Rows in `outbox`, `messages`, `message_recipients`, `task_events`, `wake_attempts` | SQLite: `COUNT(*) … WHERE scope_id = ?1` (the scope lint's rule; a SQLite database holds one scope). Postgres: `pg_stat_user_tables.n_live_tup` for the current schema (approximate, every scope, no table scan) |
| `axl_sqlite_wal_bytes` | Size of the `-wal` file | `stat` of the database path plus `-wal`; absent on Postgres and in-memory SQLite |

New store surface: `Store::db_stats(table_rows: bool)` (pool counts, optional row counts, WAL
size) and `Store::observe_pool_acquire(observer)`, a callback the metered store installs so
the store does not depend on the metrics crate. Row counts are read at scrape time, at most
once per 50 s (so a once-a-minute scraper sees a fresh reading every time, and no scraper
means no cost); this follows the existing scrape-time gauges instead of adding a ticker.

**Skipped: SQLite checkpoint timing.** SQLite runs automatic checkpoints inside the commit
that crosses `wal_autocheckpoint`; timing them needs `sqlite3_wal_hook` on the raw handle of
every pooled connection. Not clean for a metrics-only change, so only the WAL size is
reported. A stall that lines up with a checkpoint shows as one slow write method while the
WAL size stays flat (SQLite reuses the file after a checkpoint, it does not shrink it).

## Harness

`examples/soak.rs` starts its server with a metrics listener on a free port, scrapes
`/metrics` at the start and end of each step and every minute, and diffs the
`axl_store_query_seconds` `_sum`, `_count` and bucket values. Each step's JSON and Markdown
get:

- the top 15 store methods by total time: calls, total s, share of store time, mean ms, and
  an approximate p95 (linear inside the histogram bucket that crosses 95%);
- the top methods per minute (Markdown only when the step is longer than two minutes);
- the pool, acquire-wait, row-count and WAL gauges at the step's end and per minute;
- the WAL file size every 5 s with the resource samples (SQLite), to line a stall up with it;
- for steps of six minutes or more, the methods whose store time per minute grew most
  (first third of the measured time against the last third, as rates over the time the
  scrapes cover);
- the server's CPU (`ps`), and `--scrape-secs` for a finer pool reading than once a minute.

## Findings

Apple M4 (10 cores), release build, default pool (10), 2 s think time, 10 agents per
project. 120 s steps: SQLite 150 and 250, Postgres 50 and 100; two 15-minute SQLite soaks
at 150; one Postgres 100 step re-run with 5 s scrapes. "Store time" is
`axl_store_query_seconds`, which includes the wait for a pool connection.

**One loop dominates.** `task_projects` + `get_task` are 79–95% of all store time on both
backends (SQLite 150: 94.8%, 250: 91.9%, soak: 90.0%; Postgres 50: 78.7%, 100: 84.4%),
about 4,600 calls/s each at 150 agents. They come from the `/v1/events` filter
(`Watcher::wants_task`, `src/http/v1.rs`): every subscriber reads the task and its extra
projects for every `TaskChanged` from another project, so the cost is subscribers × task
events, O(N²) in agents. It runs on no request's path, but it holds the pool.

**The pool is the queue.** Pool waits are 75–94% of store time (SQLite 150: 90%, 250: 94%;
Postgres 50: 75%, 100: 90.5%). Postgres at 100 agents waits a mean 6.3 ms per checkout
(724k checkouts in 120 s); with 5 s scrapes, `in_use` was at the cap of 10 in 12 of 24
readings while the server used about half a core. Minute scrapes saw 1 in use: the
contention comes in bursts, one per task event fanned out to every watcher.

**Wake calls are slow because they make many checkouts.** Their own methods are a few
percent of store time (SQLite 150: ~1.5%, Postgres 100: ~4.7%: `insert_wake_attempt`,
`defer_wake`, `count_wake_attempts`, `account_limits`, `list_settings`, `list_sessions`).
But `task_create` fans out to every session of the project: about 10
`insert_wake_attempt` and 10 `defer_wake` per create (measured on both backends), plus two
cap counts and an `account_limits` per session, about 50 checkouts in all. Each pays the
pool wait, so 50 × 6.3 ms ≈ 300 ms on Postgres 100 against a measured `task_create` p50 of
251 ms. `/v1/turn` (idle) runs `place_queued`: per queued task a full `route`, which reads
every session (`list_sessions(None)`, 0.6 ms at 150, 1.9 ms at 250) and up to six
`count_wake_attempts` per candidate. `/v1/wake/result` takes the project's routing lock
behind those.

**SQLite's slowdown over time is in writes and in two growing reads.** Call rates stay flat;
per-minute p95 goes 23 → 126–196 ms over 15 minutes. Pool wait (1.39 ms mean) and
`get_task` (1.24 → 1.32 ms) barely move. What grows (minutes 0–3 against 10–13): the
write transactions, even trivial ones: `use_token` 1.3 → 5.9 ms, `defer_wake` 0.6 → 2.6,
`upsert_agent` 0.5 → 2.5, `extend_session_leases` 0.5 → 2.1, so the wait for SQLite's
single write lock grows; and reads that scan accumulating rows: `unread_count` 1.2 → 6.0 ms
(unacked `message_recipients`, 0.7k → 11.8k rows) and `list_tasks` 0.5 → 2.0 ms.
`wake_attempts` grows most (104k rows) but `count_wake_attempts` stays at 0.2 ms. Which
write holds the lock longer was not pinned down; method timings cannot separate a write's
lock wait from its hold time.

**The 5 s stall did not recur.** Worst single call: 1.57 s and 0.88 s in the two soaks; no
busy or locked errors. The WAL file grew in steps from 4.1 to 5.4–5.8 MB (never reset, as
expected while readers are always active); the worst minutes sometimes follow a WAL step,
but there is no stall to line up with, and checkpoint timing is not measured.

### Candidate fixes, ranked by the store time they would remove

| # | Fix | Measured share removed |
|---|---|---|
| 1 | Decide `/v1/events` task filtering without the store: carry the owner, creator and extra projects in `TaskChanged` (or cache them per event, not per subscriber) | 79–95% of store time, and most of the pool wait with it |
| 2 | Larger default pool (Postgres) | Bounded by pool wait, 75–90% today; re-measure after 1, which removes most of the demand. On SQLite it does not help writes |
| 3 | Batch wake-routing queries: one cap/give-up read per route or fan-out instead of per session, one `account_limits` read per host, `reserved_for` by task instead of every session | 1.5% (SQLite 150) to 4.7% (Postgres 100) of store time, but about 40 of the ~50 checkouts per `task_create`, so most of the wake calls' latency once the pool is free |
| 4 | Inbox retention or an index for unacked rows; `list_tasks` over done tasks | under 1% now, but growing 4–5× in 15 minutes; part of the SQLite drift |
| 5 | Background WAL checkpoints | not measurable here: no stall, no busy errors, WAL stays under 6 MB. The growing write-lock wait (about 5% of store time by minute 13) is the drift to explain first |
