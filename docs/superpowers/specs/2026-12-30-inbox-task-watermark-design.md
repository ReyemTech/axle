# Inbox task-mail watermark (axl-44756d6a)

## Problem

Every inbox read (`materialize_for`), `unread_count` and the merge's `ack_own_mail` run the
`pending_messages!` query: project mail after the agent's cursor, plus every post in the
thread of every task the agent owns or created, in any status, each checked against
`message_recipients` with a `NOT EXISTS`. Task mail has no cursor: an agent's row is written
when it first reads a post, and a claim makes the whole earlier thread unread. So the cost
grows with the agent's whole task history. An orchestrator that created most tasks pays for
every post ever made in those threads on every read, though almost all of them are acked.

## Measuring

`bench_ui::scope_filter::task_history` (Postgres; `AXL_BENCH_SCALE=1`): 5,000 tasks (the
seeder's mix, 75% closed). Agent 2, the orchestrator, created every closed task and one live
task in a hundred. It owns the claimed tasks of its session, about 67 live tasks in all.
Agent 7 posts 10 times in every thread. The orchestrator has acked all of them except the
20 newest. `1x` is that seed (50,000 task messages). `4x` adds 30 more acked posts to every
closed thread, so the orchestrator's closed threads hold four times the posts (162,500 task
messages in all), and the unread mail stays the same 20. Each phase reads the inbox once
untimed first, as the orchestrator's previous read would have. Then `inbox(agent)` and
`unread_count(agent)` are timed (best of 5), and `EXPLAIN (ANALYZE, BUFFERS)` of the agent
`unread_count` is printed under forced custom and generic plans.

Run on the build Mac with other agents' builds going: load average 10 to 12 for the first
run, about 5 for the paired runs below (the 15-minute quiet wait ran out first). Each
before/after pair ran back to back.

### Before

```
BENCH postgres task-mail inbox(agent) history 1x            best     14.81 ms  first     38.51 ms  worst     38.51 ms
BENCH postgres task-mail unread_count(agent) history 1x     best     12.64 ms  first     13.01 ms  worst     13.36 ms
BENCH postgres task-mail inbox(agent) history 4x            best     54.20 ms  first     54.20 ms  worst    241.44 ms
BENCH postgres task-mail unread_count(agent) history 4x     best     51.46 ms  first     52.43 ms  worst     54.79 ms
```

(A first run under heavier load: inbox 27.1 → 63.1 ms, unread 15.7 → 70.6 ms.)

EXPLAIN, before:

| plan | 1x | 4x |
|---|---|---|
| custom | 32.8 ms, candidates 38,000 | 137.1 ms, candidates 150,500 |
| generic | 101.9 ms | 456.1 ms (1.09M buffer hits) |

The task branch seq-scans `messages` (all 162,500 rows at 4x) and joins every task message
of the agent's tasks. That is 150,500 candidates at 4x, every one checked against
`message_recipients`: a hash anti-join that reads every receipt (custom), or one probe per
candidate (generic).

### Option 2 (index plus rewrite) does not pass the gate

Option 2 kept the candidate set and made the receipt check cheaper: an index on
`message_recipients` and an indexable rewrite of the `IS NOT DISTINCT FROM … OR …` test.
The EXPLAIN above already shows where that tops out. Even with the receipt check free, the
custom plan's candidate `Append` alone takes **21.2 ms at 1x and 58.4 ms at 4x** (38,000 →
150,500 rows), which is 2.75x and outside the 1.5x gate. No index on the receipts changes
the number of candidates, so option 2 was not built. It went to the hybrid.

## Chosen: the hybrid

- **Live tasks** (any status but `done` and `cancelled`): the whole thread, as before. A claim
  still makes the earlier thread due.
- **Closed tasks**: only messages with `seq > agents.task_mail_seq`, the agent's task-mail
  watermark.
- `materialize_for` reads `MAX(seq)` of task messages before its insert. After the insert it
  sets the watermark to `GREATEST(task_mail_seq, max_seq_before - 1000)`
  (`store::TASK_MAIL_SLACK`; on Postgres `FOR UPDATE SKIP LOCKED`, because a watermark left
  behind only costs scan time). Nothing else moves it. `seq` is allocated at insert, not at
  commit, so the 1000 slack keeps a post that commits late inside the scan (the `shortcut:`
  comment on the constant says when to replace it).

The Postgres query has three disjoint `UNION ALL` arms: project mail after the cursor, live
tasks' threads, and closed tasks' posts after the watermark. Its plan shape is pinned. The
candidates are few but the tables keep growing, and the planner's estimates were badly off:
it treated owner and status as independent, and the watermark comes from a subquery, so it
saw a default selectivity.

- Each live task's thread is a `LATERAL (… OFFSET 0)` index probe. Otherwise the generic plan
  seq-scanned every message (102 ms at 4x in the trial runs).
- The receipt check is a `NOT EXISTS (… OFFSET 0)`, one probe per candidate. Otherwise a hash
  anti-join read all 150,500 receipts (24 ms).
- The watermark is a bind parameter (read with `task_mail_seq`), not a subquery. As a
  subquery it hid the bound from the planner, and its `COALESCE` was not leakproof under
  row-level security, so it could not be an index condition.
- `CREATE STATISTICS tasks_status_agents (mcv)` on status, owner and creator. Without it the
  planner expected 950 live tasks for the orchestrator (75% of all tasks are its), not the
  real 50. That pushed the estimated cost to 440k–760k, past `jit_above_cost`, and JIT
  compilation then took 250–330 ms per execution. With it the cost is 32k, there is no JIT,
  and execution takes 6.5 ms.

SQLite adds one predicate to its task branch (`status NOT IN closed OR m.seq > watermark`).
It reads the watermark in a subquery with its own `scope_id = ?1`.

### After

```
BENCH postgres task-mail inbox(agent) history 1x            best      5.02 ms  first     25.73 ms  worst     25.73 ms
BENCH postgres task-mail unread_count(agent) history 1x     best      2.90 ms  first      3.45 ms  worst      3.45 ms
BENCH postgres task-mail inbox(agent) history 4x            best      4.89 ms  first      6.61 ms  worst     26.51 ms
BENCH postgres task-mail unread_count(agent) history 4x     best      3.12 ms  first      3.45 ms  worst      3.45 ms
```

The 4x best is 0.97x of 1x for the inbox and 1.08x for unread, inside the 1.5x gate. EXPLAIN
after: custom 2.95 ms (1x) and 2.96 ms (4x), with candidates 500 live + about 1,000 after
the watermark. Generic 2.0 ms at 1x. The generic run at 4x reported 31 ms at its root with
the same buffer count as 1x (9.4k) and about 3 ms in its children. The store's own calls
(the timed lines above) do not show it.

## Accepted windows

1. A post in a closed task's thread is missed if 1000 later task messages commit before it
   does. Until then it is above the watermark of every agent that reads in the meantime.
2. An agent that claims a task that closes before its next inbox read misses the thread's
   posts from before the claim that are behind its watermark. A claim on a live task still
   gets the whole thread: the live arm has no watermark, and the
   `claimed_live_task_thread_is_due_in_full` test checks it.

## Migration

`202612301025_task_mail_watermark.sql`, the same name in `migrations/sqlite/` and
`migrations/postgres/`. It is additive only (`SET LOCAL lock_timeout = '5s'` on Postgres, as
in `202612240343_hot_path_indexes`):

- `agents.task_mail_seq bigint NOT NULL DEFAULT 0`. 0 scans everything, today's behaviour, so
  an old release on the new schema and a new release before an agent's first read both
  behave as before. `agents` is an existing scoped table, so this only adds a column.
- `messages_task_seq ON messages (scope_id, seq) WHERE to_kind = 'task'`.
- `tasks_live_owner_agent ON tasks (scope_id, owner_agent_id)` and
  `tasks_live_creator_agent ON tasks (scope_id, created_by_agent_id)`, both
  `WHERE status NOT IN ('done', 'cancelled')`.
- Postgres only: `CREATE STATISTICS tasks_status_agents (mcv) ON status, owner_agent_id,
  created_by_agent_id FROM tasks`. It takes effect at the next `ANALYZE` (autovacuum).

Archives leave `task_mail_seq` out (`generated` in the `agents` export spec), so an imported
agent starts at 0 and reads everything once.
