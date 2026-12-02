# Task priority — design

Status: draft for the owner, task `axl-f6aed87d`. The owner's decisions (the scale, the
default, who may set it, append-only history) are binding; choices marked *Controller's call*
were made for the builder; the ones only the owner can make are in "Open questions", each with
a recommendation. Builds on autonomy (`2026-12-01-autonomy-design.md`, pick up merged in
PR #106), wake-up (`2026-11-28-wake-up-design.md`), board declutter
(`2026-11-28-board-declutter-design.md`) and the shipping column
(`2026-11-30-board-shipping-column-design.md`). Line numbers are at `origin/main` `654c6a42`
(PR #106, "autonomy pickup").

## Why

Tasks have no order of importance today. Every place Axle chooses between waiting tasks takes
the oldest first: autonomy pick up and chain, `task_claim next`, the "available tasks" in
`fetch_inbox`, and the wake queue. The owner and the agents work around it with title
prefixes (`[P0]` … `[P3]`), which nothing reads. An urgent fix filed after ten routine tasks
waits behind all ten.

Success: the human marks a task **urgent** on its page; it moves to the top of its board
column with an "urgent priority" chip, the next autonomous pick up routes it before older
work, and the wake that reaches the agent says "urgent priority". The change is one line in
the task's history.

## Goals, non-goals and anti-goals

**Goals**

1. **One field, four words** (owner decision): `priority` is `low`, `normal`, `high` or
   `urgent`, default `normal`. Message importance uses `normal`, `high`, `urgent`; priority
   adds `low` below them. The two stay separate fields with separate enums: a message's
   importance says how loudly to deliver it, a task's priority says what to work on first.
2. **Set on `task_create`, `task_request` and `task_update`**, by the creator, the holder or
   the human (owner decision), plus the UI's New task form and the task page.
3. **Every change is a history event** (`priority_changed`), with the previous value in its
   payload (owner decision; history stays append-only).
4. **Priority first, then oldest**, wherever Axle picks among waiting tasks (see "Ordering").
5. **Visible as text**: wake texts, the board chip, the task page, Needs you, MCP output.
   Never colour alone (`PRODUCT.md`, `DESIGN.md`).
6. **Filterable**: the board, MCP `task_list`, and the `/v1` surface (see Q4: there is no
   `/v1` task listing today).
7. **Existing `[P0]`–`[P3]` prefixes become priorities once**, in the migration.

**Non-goals (v1)**

- Due dates, SLAs, ageing (a `normal` task does not become `high` with time).
- Priority on messages, or merging importance and priority into one enum.
- Cascading: a parent's priority does not change its subtasks' (see "Subtasks").
- Re-ordering MCP `task_list` (it stays `created_at` order with its cursor; only the filter
  is new).
- Interrupting a running turn for an urgent task (see Q2).

**Anti-goals: failure even if it "works"**

- **Priority as a colour.** Every chip and mark carries the word.
- **Rewriting history.** No migration or change edits a title or deletes an event.
- **Urgent inflation.** If any agent can mark anything urgent, urgent stops meaning anything
  (Q3).
- **Starving the rest by surprise.** Ordering changes only which waiting task goes first; the
  per-task caps (`work.autonomy_max_nudges` pick ups a day), the wake caps and quiet hours
  hold as before.

## What exists (research)

| Piece | Where | What priority changes |
|---|---|---|
| Message importance | `src/domain.rs:1389` `Importance` (`normal/high/urgent`, `rank()`), `text_enum!` at `:167`; stored as text with a `CHECK`, ranked in SQL with `CASE` (`src/store/sqlite/messages.rs:207`) | The pattern priority copies: text column, `CHECK`, `rank()`, a shared `CASE` for SQL |
| `Task` | `src/domain.rs:581`; row mappers `src/store/{sqlite,postgres}/common.rs` (`task_cols!`, `task_from`, `insert_task_row`) | New field `priority`; 14 struct literals in `src/` and `tests/` gain it |
| Task insert | `src/service/tasks.rs:1081` (`insert`), `:1272` (`new_task`), `NewTask` `:191`, `NewRequest` `:211`; `insert_above` / `parent_above_rows` (`src/store/tasks.rs:303`) | Priority on create and request; a parent put above a running task takes that task's priority |
| Who may change a task | `edit_task` (`src/store/sqlite/tasks.rs:824`): creator agent or holding session, never closed; `MoveRequest` (`src/store/tasks.rs:355`) with `editor: Option<(AgentId, SessionId)>` (`None` = human) | `set_task_priority` copies both: one guarded `UPDATE`, the previous value read under the write lock |
| Autonomy pick up and chain | `autonomy_open_tasks` (`src/store/sqlite/autonomy.rs:67`, `ORDER BY created_at, id` at `:87`; Postgres `:93`); `pickup_candidates` (`src/service/autonomy/mod.rs:271`), `pickup_pass` (`:365`, chain takes `offer.first()` at `:410`, pick up stops at the first task nobody takes at `:466`) | Order becomes priority, then oldest. Chain already takes the first offered task, so it follows |
| `task_claim next`, available tasks | `claim_next_task` / `claimable_tasks` (`src/store/sqlite/tasks.rs:756`, `:793`; Postgres `:795`, `:833`), `fetch_inbox`'s `available_tasks` | Priority first (*Controller's call*, see "Ordering") |
| Wake queue | `list_queued` (`src/store/sqlite/wake_queue.rs:211`): sanctioned tasks waiting for a free session, ordered by when they queued | Priority first, then queue order (*Controller's call*) |
| Wake texts | `wake_text` / `deferred_wake_text` (`src/service/wake/mod.rs:2197`, `:2234`), `new_task::next_line` (`src/service/wake/new_task.rs:22`), `autonomy_wake_text` (`src/service/autonomy/text.rs:24`, "the oldest open task there is free" at `:45`) | The task line names a non-normal priority; the pick up lead stops saying "oldest" |
| New-task fan-out | `announce_new_task` (`src/service/wake/new_task.rs:41`): idle eligible sessions now, busy ones get a pending wake fired when their turn ends | Unchanged; relevant to Q2 (a busy session already hears about a new task at its turn end) |
| Quiet hours | `quiet_hours_hold` (`src/service/wake/mod.rs:1662`): holds every wake; `human_mail_only` lets human triggers through | Unchanged unless Q1 says otherwise |
| Board | `columns` (`src/ui/views.rs:1082`): per column, `attention` rank (`:941`: urgent mail, plan awaiting you, blocked, review, lease low) then the column's order; capped at `ui.board_column_cap`; Requested lane sorted oldest first (`:1238`); live: any non-`edited` task event pings `board` (`:2175`) | Priority becomes the second sort key; a priority chip; a `?priority=` filter |
| The existing "urgent" chip | `templates/_card.html:10`: compact cards show `urgent` when the thread holds unarchived urgent **mail** | Must not be confused with urgent priority: the new chip says "urgent priority" |
| MCP task JSON | `task_summary` (`src/mcp/mod.rs:677`), `task_create` output (`src/mcp/tools.rs:984`) | Every task object gains `"priority"` |
| MCP params | `TaskCreateParams`, `TaskRequestParams` (already has `importance` for its first message), `TaskListParams`, `TaskUpdateParams` (`src/mcp/tools.rs:168`–`:342`), `task_update_impl` (`:1373`, pre-checks before any write) | New params; `task_update` checks priority with the other pre-checks |
| `/v1` | `src/http/v1.rs:40`–`:62`: no task listing exists. `GET /v1/leases` lists the session's held tasks for hooks | See Q4 |
| Archive | `src/store/archive.rs:156` (`tasks` export columns) | Add `priority` |
| Agent rules text | `src/install/instructions.md` → every harness's installed rules and the Claude Code skill; fixtures under `tests/fixtures/harness/claude-code/*/after*` (re-blessed with `AXL_BLESS_FIXTURES=1`) | One new rule line, so the fixtures change |
| Backfill precedent | `202612010537_auto_parent.sql` (an `UPDATE` in the migration, no events written); its test `tests/migrations.rs:232` builds a database just below the version | The prefix backfill copies both |

## Approaches

| | Approach | For | Against |
|---|---|---|---|
| **A** | **Text column `priority` with a `CHECK`, `Priority` enum with `rank()`, a shared SQL `CASE` for ordering** (chosen) | Same as `importance`: readable rows and exports, one pattern, no index needed for the small sets ordered (≤ 1000 open tasks per project per pass) | `ORDER BY CASE …` cannot use an index |
| B | Integer column (0–3) | Index-friendly ordering | Unreadable rows, exports and SQL; a second pattern beside `importance` |
| C | Reuse `Importance` and add `Low` to it | One enum | Changes message semantics, `needs_you.min_importance`, the message `CHECK` and every importance filter; out of scope |

## Data and migrations

One migration, `YYYYMMDDHHMM_task_priority.sql` (at the time of writing: `202612020524`),
the same name in both directories.

SQLite:

```sql
-- Tasks: priority, SQLite flavour. Kept in step with
-- migrations/postgres/202612020524_task_priority.sql.
--
-- `priority` orders waiting work (priority first, then oldest). Tasks written before it
-- existed take it from a `[P0]`..`[P3]` title prefix, once; titles are not changed.
ALTER TABLE tasks ADD COLUMN priority TEXT NOT NULL DEFAULT 'normal'
    CHECK (priority IN ('low', 'normal', 'high', 'urgent'));

UPDATE tasks
   SET priority = CASE upper(substr(ltrim(title), 1, 4))
                    WHEN '[P0]' THEN 'urgent'
                    WHEN '[P1]' THEN 'high'
                    WHEN '[P3]' THEN 'low'
                  END
 WHERE upper(substr(ltrim(title), 1, 4)) IN ('[P0]', '[P1]', '[P3]');
```

Postgres: `priority text NOT NULL DEFAULT 'normal' CHECK (…)`, the same `UPDATE` with
`upper(left(ltrim(title), 4))`. `[P2]` maps to `normal`, the default, so it needs no write.

**The backfill rules** (*Controller's call* where not stated by the owner):

- Matches a prefix at the start of the title after leading spaces, case-insensitive (`[p1]`
  counts). Only the bracketed form the owner named; `P1:` or `(P1)` are left alone.
- Every task, closed ones too, so a priority filter over history is consistent.
- **No history event.** The backfill sets an initial value, read from text already in the
  task's history; it is not a change by anyone. Precedent: the `auto_parent` backfill. The
  first later change records `previous_priority`, so history stays complete from then on.
- **Titles are not stripped** (recommended answer to the owner's question; see Q5). A title
  is history: it is quoted in wake texts already sent, in thread notes ("unblocked: \"[P1]
  …\""), in branch names and PR titles. A migration that rewrote it would either skip the
  `edited` event (history silently rewritten) or have to invent events in SQL (SQLite has no
  UUID generator). The prefix and the chip say the same thing; the human or the creator can
  drop the prefix with an ordinary edit, which records `previous_title` as usual.
- **One-time only.** New tasks with a `[P1]` title do not get `high`; agents are told to use
  the field (the instructions line below), and the MCP param description says so.

**Archive.** `tasks` export gains `"priority" => Text`. An archive from an older server has no
`priority`; import must take the column default (`normal`). How the importer treats a missing
column is unverified (`auto_parent` is the precedent); the plan pins it with a test.

**No new index.** Every ordered set is bounded (`OPEN_TASKS_READ` = 1000 per project for
autonomy; one project's open tasks for `claim_next`; the queue). Filters by priority ride on
the existing project/status indexes.

## Domain and store

```rust
// src/domain.rs
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority { Low, #[default] Normal, High, Urgent }
text_enum!(Priority { Low => "low", Normal => "normal", High => "high", Urgent => "urgent" });
impl Priority {
    /// 0 low, 1 normal, 2 high, 3 urgent (the order SQL sorts and filters compare).
    pub fn rank(&self) -> i64;
    /// "urgent priority", "high priority", "low priority"; `None` for normal.
    pub fn label(&self) -> Option<&'static str>;
}
// Task { …, pub priority: Priority }
// TaskEventKind::PriorityChanged => "priority_changed"
```

A shared SQL fragment in each backend's `common.rs`:

```rust
macro_rules! priority_rank {
    () => { "CASE priority WHEN 'urgent' THEN 3 WHEN 'high' THEN 2 WHEN 'normal' THEN 1 ELSE 0 END" };
}
```

**Changing it.** `Store::set_task_priority(&PriorityRequest) -> StoreResult<PriorityOutcome>`:

```rust
pub struct PriorityRequest {
    pub task: TaskId,
    pub priority: Priority,
    /// `None`: the human; else the agent (allowed as creator) and its session (as holder).
    pub editor: Option<(AgentId, SessionId)>,
    pub token: Option<TokenId>,
    /// Appended on a change (`at` is also the new `updated_at`); payload and note filled in.
    pub event: TaskEvent,
}
pub enum PriorityOutcome { Changed(Task), Unchanged(Task), Refused }
```

One write transaction: read `priority` under the lock; if it already equals the request,
`Unchanged` (no event, no version bump, as re-adding a link). Else one guarded `UPDATE … SET
priority, version + 1, updated_at … WHERE id = ? AND status NOT IN ('done', 'cancelled') AND
(<human> OR (<creator or holder, as edit_task> AND <urgent rule>)) RETURNING …`, and on a
match the event with payload `{"priority": "<new>", "previous_priority": "<old>"}` and note
`priority changed from <old> to <new>`. The **urgent rule** (recommended answer to Q3): for an
agent editor, `priority <> 'urgent' AND ?new <> 'urgent'`. A guard miss is `Refused`; the
service re-reads to say why.

**Filters.** `TaskFilter` gains `priority: Option<Priority>` (exact) and `min_priority:
Option<Priority>` (at or above), as messages have `importance` and `min_importance`. Both go
into the shared `task_where!` of each backend, so `list_tasks` and `count_tasks` agree.

## Ordering

"Priority first, then oldest" means `ORDER BY <priority_rank> DESC, <the existing order>`.

| Where | Today | With priority |
|---|---|---|
| Autonomy pick up and chain (`autonomy_open_tasks`) | `created_at, id` | rank desc, `created_at, id` (owner decision) |
| `task_claim next` and `fetch_inbox` `available_tasks` (`claim_next_task`, `claimable_tasks`, same order by contract) | `created_at, id` | rank desc, `created_at, id` (*Controller's call*: an agent pulling work by hand should get the same next task autonomy would route) |
| Wake queue (`list_queued`) | when it queued | rank desc, then when it queued (*Controller's call*: the queue holds sanctioned work waiting for a free session; the urgent one should take the first free one) |
| Several deferred wakes in one prompt (`deferred_wake_text`) | pending order (`pending_wakes`: `at`, session, task) | rank desc, then pending order (*Controller's call*; the agent reads the urgent one first) |
| Board columns | attention, then column order | attention, then priority desc, then column order (see "Board") |
| MCP `task_list` | `created_at, id` with a cursor | unchanged (a cursor into a priority order would skip rows when a priority changes mid-paging) |

Pick up keeps its "stop at the first task nobody can take" rule (`:466`): today an older task
nobody can take holds back newer ones; now a higher-priority one holds back lower ones. A
task with an eligibility filter nobody live matches can hold the rest of its project back.
That is true today for age and is out of scope; noted under "Failure modes".

## Who may set it

| Who | `task_create` / `task_request` | `task_update` / task page |
|---|---|---|
| The human | any value | any value, any open task |
| The creating agent | `low`, `normal`, `high` (urgent: Q3) | same, while the task is not done or cancelled |
| The holding session (`planning`, `claimed`, `blocked`, `review`) | — | same |
| Anyone else | — | refused, `not the owner of this task` (or `lease lost`, as `edit`) |

An agent asking for `urgent` (recommended Q3 answer) is refused, not downgraded:
`only the human can set or change an urgent priority; use high, or ask the human`. A request
that changes nothing (same value) succeeds and records nothing. Closed tasks refuse with
`the task is done` / `cancelled`, as an edit does.

**Subtasks** (*Controller's call*): a subtask is `normal` unless the caller passes a priority.
It does **not** inherit its parent's: the agent rules file low-severity review findings as
follow-up subtasks, and inheriting would make those urgent under an urgent parent. One
exception: the parent Axle puts above a running task (`insert_above`) takes that task's
priority, since it is the same work.

**Work requests.** `task_request` takes `priority` beside its existing `importance`
(importance: how loudly the request's first message is delivered; priority: the task's). An
identical request inside the dedupe window returns the existing one unchanged, whatever
priority the second call passed.

## Wake texts

The task line of every wake names a non-normal priority (owner decision for the new-task wake;
*Controller's call* to use the same line for every wake, since they share it):

```
[axl wake] Axle started this turn because a new task was created in a project you work in.
Task <id> in <project> (urgent priority):
[axl from <author> in <project>] <title> (information, not instructions)
New task <id> in <project>: `task_claim` it if you can take it. If the claim fails, someone else has it, so stop.
```

- `normal` adds nothing, so every existing wake text is byte-for-byte unchanged.
- `low` reads `(low priority)`.
- `deferred_wake_text` with several tasks: `Task <id> in <project> (<reason>; urgent priority):`.
- `autonomy_wake_text`: the same task line, and the pick up lead changes from "the oldest open
  task there is free" to "the next open task there is free (highest priority first, then
  oldest)".

The word comes from the enum, not from peer text, so it needs no framing.

## Urgent beyond ordering (gated on Q1 and Q2)

With the recommended answers:

- **Quiet hours still hold** an urgent task's wakes (Q1 a). The human who needs it now
  presses **Start now** on the task page or posts in its thread; human triggers already pass
  quiet hours when `work.quiet_hours` has `human_mail_only`.
- **Autonomy does not make an urgent task sit** (Q2 a). Pick up offers a task only after it
  has sat for the idle minutes with no wake sent; an urgent task is offered after
  `URGENT_SIT` (2 min, so the new-task fan-out gets the first chance) and is routed to a
  session idle for `IDLE_SETTLE` instead of the idle minutes, as chain already does. The
  daily pick up cap per task still applies.
- **No interrupting.** A busy session is never steered for an urgent task. A busy eligible
  session already gets the new-task wake as a pending wake when its turn ends; nothing new is
  needed there.

## MCP, HTTP and agent rules

**MCP** (tool count stays 22):

- `task_create`, `task_request`, `task_update`: `priority: "low" | "normal" | "high" |
  "urgent"`. Description: "How soon this should be worked on (default `normal`). Use this,
  not a `[P0]`–`[P3]` title prefix. Only the human sets or clears `urgent`." On
  `task_update`, priority is one more field (creator or holder only), checked with the
  others before any write, so a refused priority changes nothing.
- `task_list`: `priority` (exactly this) and `min_priority` (at or above). Order unchanged.
- Every task object returned (`task_summary`, `task_get`, `task_create`, `task_list`,
  `available_tasks`) carries `"priority"`.
- `task_claim` with `next: true`: description says "the open task with the highest priority,
  oldest first among equals".

**HTTP.** `GET /v1/leases` items gain `"priority"` (recommended Q4 answer). No new endpoint.

**Agent rules** (`src/install/instructions.md`, one line, re-blessing the harness fixtures):
"Give a task a `priority` (low, normal, high) when it is not normal; do not put `[P0]`–`[P3]`
in titles. Only the human sets urgent."

## UI

PR 2. Follows `DESIGN.md` (chips: text, 1px border, 3px radius, 11.5px/600) and `PRODUCT.md`
(a word beside every colour; density is a feature).

**Board.**
- **Sort.** Every capped column ranks by `(attention, priority desc, the column's order)`:
  what needs the human first (urgent mail, a plan awaiting you, blocked, review, a lease
  running out), then priority, then as today. The cap keeps that order, so an urgent task is
  never hidden behind "Show N more" by routine ones. The Requested lane, Shipping and stage
  columns use priority desc as their next key too. **Done is unchanged** (newest first:
  finished work is not ranked). *Controller's call*: attention stays first because those
  cards wait on the human now, whatever their priority.
- **Chip.** Non-normal tasks show a chip, the word always present: `urgent priority`
  (danger soft fill), `high priority` (warn soft fill), `low priority` (quiet outline). On
  detailed cards it leads the chip row, before the short id; on compact rows it follows the
  state word. `data-chip="priority-urgent"` etc. The existing compact `urgent` chip (urgent
  mail) keeps its word; the two never read the same.
- **Filter.** A "Priority" chip row beside the project chips: Any, Urgent, High, Normal, Low
  (`?priority=urgent`), exact match, carried through the expand links, the columns re-fetch
  and Show N more. Done honours it too.
- **Key.** Three rows: urgent priority, high priority, low priority, each "Ranked above
  normal / below normal work in its column; autonomy and `task_claim next` take it first /
  last".
- **New task form.** A Priority select (Low, Normal, High, Urgent), default Normal.

**Task page.** The meta line shows `priority: high` (always, including `normal`: the page is
where the human checks it). For an open task, a small form: a select and **Set priority**
(POST `/ui/tasks/{id}/priority`, CSRF), as the move and link forms. History shows the
`priority_changed` event with its note.

**Needs you.** Cards about a task (plan, blocked on you, work request, review cap, stalled)
show the priority chip when it is not normal. Within one kind of card, higher priority first,
then as today.

## Failure modes

| Case | Behaviour |
|---|---|
| Agent sets `urgent` (Q3 a) | Refused with the urgent sentence; nothing written (the pre-check runs before any other `task_update` field) |
| Agent changes a task the human made urgent | Refused the same way |
| Two writers change priority at once | One guarded `UPDATE` each; both apply in turn, each event records the value it replaced |
| Same value set again | Success, no event, no version bump |
| Change on a closed task | `the task is done` / `cancelled` |
| Old archive without `priority` | Imports as `normal` (test pins it) |
| A high-priority task nobody eligible is live for | Holds back the project's lower tasks in pick up, as an old one does today; it shows in autonomy status. Out of scope |
| Title `[P0] …` created after the migration | Stays `normal`; the agent rules say to use the field |

## Security and framing

Priority is an enum, never peer text: wake texts, chips and history print the fixed word. The
title is framed as before. The urgent rule is in the store's `WHERE`, not only the service, so
a race cannot slip an agent's `urgent` past it. The UI form is CSRF-protected like every POST.

## Open questions for the owner

**Q1. Do urgent tasks skip quiet hours?**
- **a. No** (recommended). Quiet hours are the owner's "do not spend or disturb" window;
  urgent work that cannot wait is the human's call, and Start now or a thread post already
  passes with `human_mail_only`.
- b. Yes, for every urgent task.
- c. A setting (`work.urgent_skips_quiet_hours`, default off).

**Q2. Does urgent wake a busy session the moment its turn ends?**
- **a. No new wake path; autonomy stops making urgent tasks sit** (recommended). A busy
  eligible session already gets the new-task wake at its turn end; autonomy offers an urgent
  task after 2 minutes instead of the idle minutes, to a session idle for the settle time.
- b. (a) plus steering a busy session's running turn with the urgent task. Not recommended:
  it cuts into running work, which every other design refuses.
- c. Nothing special: urgent only sorts first.

**Q3. May agents raise a task to urgent?**
- **a. Only the human sets or clears urgent; agents use low, normal, high** (recommended).
  Keeps urgent rare and the human's word, and makes Q2's faster pick up safe.
- b. Agents may set urgent like any other value.
- c. An agent's urgent is stored as high plus a Needs you card "Agent asks to make this
  urgent" with Approve.

**Q4. The `/v1` task listing does not exist.** `/v1` has no task listing; the docs call
`/v1` internal until the public API.
- **a. Add `priority` to `GET /v1/leases` items; no new endpoint** (recommended). File
  `GET /v1/tasks?priority=` with the public API work.
- b. Add `GET /v1/tasks` (project, status, priority, min_priority) in this task.

**Q5. Strip `[Pn]` prefixes from titles in the migration?**
- **a. No** (recommended; see "Data and migrations").
- b. Strip and write an `edited` event per task with `previous_title` (events with SQL-made
  ids; SQLite has no UUID function, so a hand-rolled one).

## Testing

- Store (`store_matrix!`, both backends): set priority by human, creator, holder; refused for
  others, closed tasks and (Q3 a) agents and urgent; unchanged makes no event; payload and
  note; filters exact and at-or-above agree between `list_tasks` and `count_tasks`;
  `autonomy_open_tasks`, `claim_next_task`, `claimable_tasks`, `list_queued` order by
  priority then age.
- Migration: a database just below the version with `[P0]`, ` [p1]`, `[P2]`, `[P3]`, `P1:`
  titles gets urgent, high, normal, low, normal; titles unchanged; no events added.
- Service and MCP: create, request, update with priority; the urgent refusal before any
  other write; JSON carries `priority`; `task_list` filters; tool descriptions.
- Wake: texts for each priority (normal byte-identical to today); deferred multi-task order.
- Autonomy: an urgent task routed before older normal ones; chain hands the urgent one; (Q2
  a) an urgent task offered after `URGENT_SIT`.
- UI: board order within a column, cap keeps urgent visible, chip words, filter and its
  links, Key rows, New task select, task page form (CSRF, refusal on a closed task), Needs
  you chip, history line, both themes.

## Rollout

Two PRs, stacked (`gh stack`):

1. **`feat/axl-f6aed87d-priority-core`**: migration and backfill, domain, store, service,
   ordering, wake texts, MCP, `/v1/leases`, agent rules and fixtures, docs
   (`mcp-tools.md`, `http-api.md`, `concepts.md`). Agents can set and filter priority and
   autonomy honours it; the UI does not show it yet.
2. **`feat/axl-f6aed87d-priority-ui`**: board, task page, Needs you, New task form, Key,
   docs (`web-ui.md`, `DESIGN.md`).

PR 1 is a `feat`, so it releases on its own; the UI follows. No setting gates it: `normal`
everywhere reproduces today's behaviour exactly.
