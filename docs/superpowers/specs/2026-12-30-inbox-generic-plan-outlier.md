# Inbox query: the forced-generic-plan 31 ms outlier at 4x history

Task axl-8b215945. Follows `2026-12-30-inbox-task-watermark-design.md`. Its "After" section
reported one odd number: the agent `unread_count` query (`pending_messages!`,
`src/store/postgres/common.rs`) under `force_generic_plan` at 4x history took 31 ms at its
root, with about 3 ms in its children and the same 9.4k buffers as at 1x. The store's own
timed calls did not show it.

Verdict: JIT. Under a generic plan at 4x the estimated cost (123.9k) passes
`jit_above_cost` (100k), and JIT compilation (about 28 ms, almost all of it emission) is
charged to the root node. With `SET jit = off` the same generic plan runs in 2.0 ms. The
server never picks that plan itself: under `plan_cache_mode = auto` it keeps the custom
plan, whose cost (31.6k) stays below the threshold. No fix is needed for the read path.

## Hypotheses

1. JIT under the generic plan: the generic estimate passes `jit_above_cost` at 4x only.
   **Confirmed**, but the cost does not come from the default selectivity of `seq > $3`, as
   first guessed. It comes from arm 2 (see below).
2. Single-sample noise. **Ruled out**: three generic runs per phase agree within 1.5 ms
   (29.6 to 31.5 ms at 4x, over two bench runs).
3. A different generic plan shape. **Ruled out** as the cause: the generic plan differs in
   arm 3 (a nested loop instead of a hash join), but it is slightly faster than the custom
   one once JIT is off (2.0 ms against 2.2 ms), with more buffers (9.4k against 6.7k).
4. Statistics shifts feeding hypothesis 1. **Part of the cause**: longer threads raise the
   per-task probe cost, and the generic plan cannot use the extended statistics for the
   agent (below).

## How it was measured

`bench_ui::scope_filter::task_history` (`tests/bench_ui.rs`) now prints
`EXPLAIN (ANALYZE, BUFFERS)` with costs and the JIT footer: three runs each under
`force_custom_plan`, `force_generic_plan`, and `force_generic_plan` with `SET jit = off`,
one `force_custom_plan` run at watermark 0 with JIT on and one with it off, and one run
under `plan_cache_mode = auto` after six plain executions (a `$3` in that plan would mean
the server chose the generic plan). Each pass re-prepares the statement.

```sh
AXL_BENCH_SCALE=1 cargo test --release --features pg-tests --test misc bench_ui::scope_filter::task_history -- --ignored --nocapture
```

PostgreSQL 17.11 (Debian, aarch64, in Docker) with default settings: `jit = on`,
`jit_above_cost = 100000` (and the default 500000 for inlining and optimization). The bench
ran twice on a quiet machine (no other `cargo` or `rustc`), load average 2.1 to 3.0. Data:
50,000 task messages at 1x, 162,500 at 4x; the orchestrator has 50 live tasks.

Production `pg_stat_statements` was not checked: this work had no access to the production
database, so there is no production number for this query here.

## Results

Second bench run; the first agrees within 1.3 ms on every root time (it had no
watermark-0 run with JIT off). "Root ms" is the root node's actual total time;
"children ms" is the larger of the two `InitPlan` aggregates under it.

| Phase | Mode | Root cost | Root ms | Children ms | Buffers (hit) | JIT |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| 1x | `force_custom_plan` (3 runs) | 14,810 | 1.9 to 2.2 | 1.9 to 2.1 | 5,669 | none |
| 1x | `force_generic_plan` (3 runs) | 35,015 | 1.7 | 1.6 | 8,422 | none |
| 1x | `force_generic_plan`, `jit = off` (3 runs) | 35,015 | 1.7 to 1.8 | 1.6 to 1.7 | 8,422 | off |
| 1x | `plan_cache_mode = auto` after 6 | 14,810 | 1.9 | 1.8 | 5,669 | none (custom plan, no `$3`) |
| 1x | `force_custom_plan`, watermark 0 | 401,008 | 67.9 | 41.6 | 154,244 | 129 functions, 28.4 ms (no inlining or optimization) |
| 1x | `force_custom_plan`, watermark 0, `jit = off` | 401,008 | 35.4 | 35.3 | 154,244 | off |
| 4x | `force_custom_plan` (3 runs) | 31,582 | 2.2 to 2.9 | 2.1 to 2.8 | 6,669 | none |
| 4x | `force_generic_plan` (3 runs) | 123,866 | 28.4 to 29.7 | 2.2 to 2.6 | 9,422 | 137 functions, 27.7 to 28.8 ms (emission 25 ms) |
| 4x | `force_generic_plan`, `jit = off` (3 runs) | 123,866 | 2.0 to 2.2 | 1.9 to 2.1 | 9,422 | off |
| 4x | `plan_cache_mode = auto` after 6 | 31,582 | 2.2 | 2.2 | 6,669 | none (custom plan, no `$3`) |
| 4x | `force_custom_plan`, watermark 0 | 1,304,665 | 463.7 | 139.9 | 607,238 | 131 functions, 325.3 ms (inlining 30, optimization 155, emission 138) |
| 4x | `force_custom_plan`, watermark 0, `jit = off` | 1,304,665 | 144.4 | 144.3 | 607,494 | off |

On every JIT line the root time minus the children's time is close to the JIT total: JIT is
compiled when the root asks for its first row, so its time shows at the root only. That is
the "31 ms at the root, 3 ms in its children" shape the watermark doc saw.

### Where the generic cost comes from

The three arms of `pending_messages!` at 4x, estimated cost of each subquery scan:

| Arm | Custom | Generic | Why |
| --- | ---: | ---: | --- |
| 1, project cursors | 17 | 17 | same plan |
| 2, live task threads | 23,241 | 119,647 | the generic plan estimates 955 live tasks for the agent (custom: 50; actual: 50) |
| 3, closed threads after the watermark | 7,841 (hash join) | 3,725 (nested loop) | the generic plan estimates 1 row for `seq > $3`; custom 943 (actual 1,000) |

With `$1` unknown, the generic plan cannot use the `tasks_status_agents` MCV statistics
that tell the custom plan this agent has 50 live tasks, so it plans about 955 per-task
probes of `messages_task_kind`. Each probe's estimate grows with the average thread length:
24.5 at 1x (10 posts a thread) against 114 at 4x (about 33). 955 probes of 114 is about
110k, which passes `jit_above_cost` at 4x and stays below it at 1x (34k). The `seq > $3`
arm is cheaper under the generic plan, not dearer.

## What production runs

sqlx prepares each statement once per connection and runs it with
`plan_cache_mode = auto`. After five custom plans the server switches to the generic plan
only if the generic plan's cost is not above the average custom cost; here it is about 4x
higher at both phases, and the `auto` pass shows the custom plan (no `$3`) at both. On the
steady-state read path the custom cost is 14.8k at 1x and 31.6k at 4x, below
`jit_above_cost` (100k).

Watermark 0 is the exception. `agents.task_mail_seq` defaults to 0, so an agent's first
`materialize_for` after the watermark migration (and a new agent's, and one after an
archive import resets it) scans every closed-task post, as before the watermark. At 4x that
custom plan costs 1.3M, past `jit_above_cost` and the 500k inlining and optimization
thresholds, and JIT takes 325 ms of its 464 ms. `ack_own_mail` (agent merge) also binds 0.
The bench times the `COUNT` form of the query; `materialize_for` and `ack_own_mail` run an
`INSERT … SELECT` over the same subquery, whose costs are near but not equal. The human's
unread count does not use this query (`human_unread_sql`), so it is not affected.

## Decision

- The 31 ms outlier is JIT on a plan the server does not choose. No change to the query or
  to the store's settings for it.
- The bench keeps the new passes, so a later change that pushes the custom cost past
  `jit_above_cost`, or makes `auto` pick the generic plan, shows in its output.
- The watermark-0 read (once per agent, on the first read after the migration or an
  import, and on merges) does pass the JIT thresholds: 464 ms with JIT against 144 ms
  without at 4x. Turning JIT off for store connections would fix it, but that is a
  configuration change with its own spec; it is left to the owner as a follow-up, not built
  here.
