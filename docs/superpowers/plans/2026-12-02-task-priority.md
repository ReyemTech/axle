# Task priority Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Tasks get a `priority` (`low`, `normal`, `high`, `urgent`; default `normal`) that the creator, the holder or the human sets on `task_create`, `task_request`, `task_update`, the New task form and the task page; every change is a `priority_changed` history event. Wherever Axle picks among waiting tasks (autonomy pick up and chain, `task_claim next` and `available_tasks`, the wake queue) it takes priority first, then oldest. Wake texts name a non-normal priority; the board sorts by it inside each column and shows a text chip; the board, MCP `task_list` and `/v1/leases` expose it. Existing `[P0]`–`[P3]` title prefixes become priorities once, in the migration; titles are not changed.

**Architecture:** A text column `tasks.priority` with a `CHECK`, mapped to `domain::Priority` (`text_enum!`, `rank()` 0–3) exactly as message `importance` is. Ordering uses one shared SQL fragment, `priority_rank!()`, prepended to the existing `ORDER BY` in `autonomy_open_tasks`, `claim_next_task`, `claimable_tasks` and `list_queued`. Changes go through one guarded store method, `set_task_priority` (one write transaction: read the old value under the lock, one `UPDATE` whose `WHERE` is the who-may rule, the event with `previous_priority`), shaped like `move_task` (`editor: None` is the human). `TaskService` owns the create/request/update rules and the urgent rule; MCP, the UI and `/v1` call it. The board sorts in Rust by `(attention, priority desc, column order)`.

**Tech Stack:** Rust 2024, axum 0.8, sqlx 0.9 (SQLite + Postgres), rmcp, askama + htmx (vendored), tokio.

**Spec:** `docs/superpowers/specs/2026-12-02-task-priority-design.md` (binding; copy it in with PR 1). Also read `AGENTS.md`, `DESIGN.md`, `PRODUCT.md`, the autonomy spec ("Pick up", "Chain") and the board declutter spec (attention ranking, cap).

## Global Constraints

- **Base:** `origin/main` at or after `654c6a42` (PR #106). Branches `feat/axl-f6aed87d-priority-core` (PR 1) and `feat/axl-f6aed87d-priority-ui` (PR 2), stacked with `gh stack`. PR 1 touches `src/store/{sqlite,postgres}/{tasks,autonomy,wake_queue,common}.rs`, `src/service/{tasks,autonomy/*,wake/*}.rs`, `src/mcp/{tools,mod}.rs`; check Axle for live tasks declaring those paths before starting and stack on any that overlap.
- **Open questions gate three tasks.** Build with the spec's recommended answers unless the owner answered otherwise before the task starts: Task 9 (Q2 a: urgent does not sit), the urgent rule in Tasks 4 and 7 (Q3 a: only the human sets or clears urgent), Task 11 (Q4 a: `/v1/leases` only). Q1 a and Q5 a need no code (quiet hours untouched, titles untouched). If an answer differs, change only the gated step and its test.
- **One migration**, in PR 1: `202612020524_task_priority.sql` in both `migrations/sqlite/` and `migrations/postgres/`; re-stamp it to the UTC time of writing if built later (`YYYYMMDDHHMM_name.sql`). Never edit it once shipped.
- **Exact strings:**
  - Values: `low`, `normal`, `high`, `urgent`. Rank: low 0, normal 1, high 2, urgent 3. History kind: `priority_changed`; payload `{"priority": "<new>", "previous_priority": "<old>"}`; note `priority changed from <old> to <new>`.
  - Labels (`Priority::label`): `urgent priority`, `high priority`, `low priority`; `None` for normal.
  - Urgent refusal (`TaskError::UrgentHumanOnly`): `only the human can set or change an urgent priority; use high, or ask the human`.
  - Wake task line: `Task <id> in <project> (<label>):` when not normal, unchanged when normal. Deferred multi-task line: `Task <id> in <project> (<reason>; <label>):`. Autonomy pick up lead: `Axle started this turn because autonomy is on for <project> and the next open task there is free (highest priority first, then oldest).`
  - MCP param description (create, request, update): `How soon this should be worked on (default normal). Use this, not a [P0]-[P3] title prefix. Only the human sets or clears urgent.`
  - Instructions line (`src/install/instructions.md`): `- Give a task a priority (low, normal, high) when it is not normal; do not put [P0]-[P3] in titles. Only the human sets urgent.`
- **`normal` changes nothing observable:** every existing wake text, MCP output order and board order is identical for an all-normal database (pinned by tests in Tasks 6, 8, 15).
- **Constants:** `URGENT_SIT = Duration::minutes(2)` in `src/service/autonomy/rules.rs` (Task 9 only).
- Every new store method exists in both backends with identical semantics, a `store_matrix!` test, a one-line delegate in each backend's `mod.rs` and in `tests/common/pausing_store.rs`. Time from `Clock`, never `now()` in SQL. Guarded writes are one statement whose `WHERE` is the rule.
- Tool count stays 22 (`tests/mcp_tools.rs:226`). No settings keys are added.
- UI follows `DESIGN.md` / `PRODUCT.md`: the word on every chip, CSRF on every POST, strict CSP, both themes.
- Docs in the same PR as the behaviour: PR 1 `mcp-tools.md`, `http-api.md`, `concepts.md`, `src/install/instructions.md`; PR 2 `web-ui.md`, `DESIGN.md`.
- Each PR ends with `cargo fmt --check`, `cargo clippy --all-targets --features pg-tests -- -D warnings`, targeted tests, then the full `cargo test --features pg-tests` once. At most `work.max_parallel_builds` builds at once; shared `CARGO_TARGET_DIR`.
- Conventional commits (`feat(tasks): …`, `docs(tasks): …`). No AI or tool attribution.

## Review Focus

1. **The urgent rule is in the store's `WHERE`.** An agent editor can neither write `urgent` nor change a row that is `urgent`, even racing the human (Task 4 `agent_cannot_touch_urgent`; Task 7 `agent_urgent_refused_before_other_writes`).
2. **History is append-only and complete.** Each change writes exactly one event with the replaced value; a no-op writes none; the backfill writes none and never touches a title (Task 4 `priority_event_payload`, `same_value_no_event`; Task 2 `priority_backfill_from_title_prefix`).
3. **Ordering is priority, then the old order, everywhere Axle picks.** `autonomy_open_tasks`, `claim_next_task`, `claimable_tasks`, `list_queued` agree, and an all-normal set orders exactly as before (Task 6 `*_priority_then_oldest`, `all_normal_order_unchanged`).
4. **Filters agree.** `list_tasks` and `count_tasks` return the same set for `priority` / `min_priority` after the bind renumbering (Task 5 `priority_filters_list_and_count_agree`).
5. **No subtask inheritance.** A subtask of an urgent parent is `normal` unless given one; only `insert_above`'s new parent copies the running task's priority (Task 7 `subtask_does_not_inherit`, `parent_above_takes_running_priority`).
6. **Normal is invisible.** Wake texts byte-identical for normal; no chip for normal (Task 8 `normal_text_unchanged`; Task 14 `normal_has_no_chip`).
7. **Urgent priority is not urgent mail.** The compact board's existing `urgent` chip (mail) and the new `urgent priority` chip are distinct elements and words (Task 14 `urgent_mail_and_priority_distinct`).

---

## File Structure

| Path | Responsibility |
|---|---|
| `migrations/{sqlite,postgres}/202612020524_task_priority.sql` | Column, `CHECK`, one-time prefix backfill |
| `src/domain.rs` | `Priority`, `Task.priority`, `TaskEventKind::PriorityChanged` |
| `src/store/tasks.rs` | `PriorityRequest`, `PriorityOutcome`, `priority_payload`, `TaskFilter.{priority,min_priority}` |
| `src/store/mod.rs`, `src/store/{sqlite,postgres}/{mod,common,tasks,autonomy,wake_queue}.rs` | Row mapping, `priority_rank!`, `set_task_priority`, filters, ordering |
| `src/store/archive.rs` | Export column |
| `src/service/tasks.rs` | `NewTask.priority`, `NewRequest.priority`, `set_priority`, `check_priority`, `TaskError::UrgentHumanOnly` |
| `src/service/wake/{mod,new_task}.rs`, `src/service/autonomy/{mod,rules,text}.rs` | Wake texts, deferred order, urgent sit (gated) |
| `src/mcp/{tools,mod}.rs`, `src/install/instructions.md`, `tests/fixtures/harness/**` | Params, JSON, filter, descriptions, rules line, re-blessed fixtures |
| `src/http/v1.rs` | `/v1/leases` `priority` |
| `src/ui/{views,task_page,needs,actions,mod}.rs`, `templates/{_card,board,_columns,task,_needs_you}.html`, `static/app.css` | PR 2: chip, sort, filter, task page form, Needs you, New task select, Key |
| `docs/{mcp-tools,http-api,concepts,web-ui}.md`, `DESIGN.md` | User docs |

---

## PR 1 — core: data, store, service, ordering, MCP

### Task 1: Domain types

**Files:**
- Modify: `src/domain.rs` (`Priority` after `Importance` at `:1389`; `Task.priority` after `request_dedupe_key`; `TaskEventKind::PriorityChanged` and its `text_enum!` arm), every `Task { … }` literal (`src/domain.rs:1540`, `src/service/tasks.rs:1307`, `src/service/wake/guards.rs:169`, `src/service/autonomy/text.rs:116`, `tests/{wake_router,store_wake,autonomy_status,store_autonomy,store_delivery,store_request_admission,store_reservations,store_wake_fold}.rs`), exhaustive `TaskEventKind` matches (`src/ui/history.rs`, `src/ui/task_page.rs`, `src/mcp/tools.rs`; the compiler lists them)

**Interfaces:**
- Produces: `pub enum Priority { Low, #[default] Normal, High, Urgent }` deriving `Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize` (`snake_case`), `text_enum!`, `pub fn rank(&self) -> i64` (0..=3), `pub fn label(&self) -> Option<&'static str>`, `pub const ALL: [Priority; 4]` (low → urgent); `Task.priority: Priority`; `TaskEventKind::PriorityChanged => "priority_changed"`.

- [ ] **Step 1: Write failing unit tests** in `src/domain.rs`: `priority_round_trips` (each `as_str`/`from_str`, `"P1"` refused), `priority_rank_orders` (`low < normal < high < urgent`), `priority_labels` (normal `None`, others the exact labels), `priority_changed_kind_round_trips`.
- [ ] **Step 2: Run** `cargo test --lib domain`. Expected: FAIL (does not compile).
- [ ] **Step 3: Implement**; add `priority: Priority::Normal` to every literal; give `PriorityChanged` the same arm as `Edited` in exhaustive matches (history shows the note).
- [ ] **Step 4: Run** `cargo test --lib domain` and `cargo build --all-targets`. Expected: PASS (the row mappers fail at runtime until Task 3; no store test runs yet).
- [ ] **Step 5: Commit** `feat(tasks): priority domain type and the priority_changed history kind`.

### Task 2: Migration and backfill

**Files:**
- Create: `migrations/sqlite/202612020524_task_priority.sql`, `migrations/postgres/202612020524_task_priority.sql` (bodies exactly as the spec's "Data and migrations"; Postgres uses `upper(left(ltrim(title), 4))`)
- Test: `tests/migrations.rs`

**Interfaces:**
- Produces: `tasks.priority` (`TEXT`/`text`, `NOT NULL DEFAULT 'normal'`, `CHECK (priority IN ('low','normal','high','urgent'))`).

- [ ] **Step 1: Write the failing test** `priority_backfill_from_title_prefix` in `tests/migrations.rs`, modelled on `auto_parent_backfill_marks_existing_containers` (`:232`, `migrations_below`, `add_migration`): const `TASK_PRIORITY: i64 = 202612020524`; insert tasks titled `[P0] a`, `  [p1] b`, `[P2] c`, `[P3] d`, `P1: e`, `fix [P0] later`, one `done`; run the migration; assert urgent, high, normal, low, normal, normal, and the done one mapped too; every title byte-identical; `SELECT COUNT(*) FROM task_events` unchanged. Add `priority_check_refuses_other_values` (an `UPDATE … SET priority = 'p1'` fails).
- [ ] **Step 2: Run** `cargo test --test migrations`. Expected: FAIL (the versions check fails without both files; the backfill test fails).
- [ ] **Step 3: Write** both files.
- [ ] **Step 4: Run** `cargo test --test migrations`, and with `AXL_TEST_PG_URL=… cargo test --features pg-tests --test migrations` (the Postgres migration runs in `pg_round_trips` too). Expected: PASS.
- [ ] **Step 5: Commit** `feat(store): task priority column, filled once from [P0]-[P3] title prefixes`.

### Task 3: Row mapping and archive

**Files:**
- Modify: `src/store/sqlite/common.rs` and `src/store/postgres/common.rs` (`task_cols!` + `priority`, `task_from`, `insert_task_row`; add `macro_rules! priority_rank`), `src/store/archive.rs:169` (`"priority" => Text`)
- Test: `tests/store_tasks.rs`, `tests/store_archive.rs`

**Interfaces:**
- Produces: `priority_rank!()` = `"CASE priority WHEN 'urgent' THEN 3 WHEN 'high' THEN 2 WHEN 'normal' THEN 1 ELSE 0 END"` in each backend's `common.rs`, exported to sibling modules as `task_cols!` is.

- [ ] **Step 1: Write failing tests:** `store_matrix!(priority_round_trips, …)` (insert a task with each value, `get_task`, `list_tasks` return it); `store_matrix!(archive_carries_priority, …)` in `tests/store_archive.rs` (export, import into a fresh store, priority kept); `archive_without_priority_imports_normal` (an export line whose `tasks` row has no `priority` key imports as `normal`; if the importer refuses a missing column, make it take the column default, as `auto_parent` needed).
- [ ] **Step 2: Run** `cargo test --test store_tasks priority_round_trips` and `cargo test --test store_archive`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both backends. Expected: PASS. Then `cargo test --test store_tasks` whole, to catch mapper regressions.
- [ ] **Step 5: Commit** `feat(store): read, write and export task priority`.

### Task 4: Store — set_task_priority

**Files:**
- Modify: `src/store/tasks.rs`, `src/store/mod.rs` (trait method after `move_task`), `src/store/{sqlite,postgres}/tasks.rs` (body), both backends' `mod.rs` (delegates), `tests/common/pausing_store.rs`
- Test: `tests/store_tasks.rs`

**Interfaces:**
- Produces (`store/tasks.rs`): `pub struct PriorityRequest { pub task: TaskId, pub priority: Priority, pub editor: Option<(AgentId, SessionId)>, pub token: Option<TokenId>, pub event: TaskEvent }`; `pub enum PriorityOutcome { Changed(Task), Unchanged(Task), Refused }`; `pub fn priority_payload(new: Priority, old: Priority) -> serde_json::Value`; `pub fn priority_note(new: Priority, old: Priority) -> String`.
- Trait: `async fn set_task_priority(&self, req: &PriorityRequest) -> StoreResult<PriorityOutcome>;`
- SQL (SQLite; Postgres the same with `$n`), inside one write transaction after reading `priority` (no row: `Refused`; equal: `Unchanged`):
  `UPDATE tasks SET priority = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3 AND status NOT IN ('done', 'cancelled') AND priority = ?6 AND (?4 IS NULL OR ((created_by_agent_id = ?4 OR (owner_session_id = ?5 AND status IN ('planning', 'claimed', 'blocked', 'review'))) AND priority <> 'urgent' AND ?1 <> 'urgent')) RETURNING <task_cols>` (`?6` the value read, so the event's `previous_priority` is exactly what was replaced). On a match insert the event with payload and note.

- [ ] **Step 1: Write failing tests** (`store_matrix!`): `human_sets_any_priority` (all four, three events in order with payloads), `creator_and_holder_set_priority`, `stranger_refused`, `closed_task_refused` (done and cancelled), `same_value_no_event` (`Unchanged`, version and events unchanged), `agent_cannot_touch_urgent` (creator to urgent: `Refused`; human sets urgent, creator then to high: `Refused`; human back to high works), `priority_event_payload` (payload and note exact).
- [ ] **Step 2: Run** `cargo test --test store_tasks priority`. Expected: FAIL.
- [ ] **Step 3: Implement** both backends, delegates, pausing store.
- [ ] **Step 4: Run** both backends. Expected: PASS.
- [ ] **Step 5: Commit** `feat(store): guarded task priority changes with history`.

### Task 5: Store — priority filters

**Files:**
- Modify: `src/store/tasks.rs` (`TaskFilter`), `src/store/sqlite/tasks.rs` (`task_where!` `:57`, `list_tasks_sql` `:111`, `list_tasks` `:642`, `count_tasks` `:663`), `src/store/postgres/tasks.rs` (the same at `:640`–`:700`)
- Test: `tests/store_tasks.rs`

**Interfaces:**
- Produces: `TaskFilter { …, pub priority: Option<Priority>, pub min_priority: Option<Priority> }`. In `task_where!`: `AND (?9 IS NULL OR priority = ?9) AND (?10 IS NULL OR <priority_rank> >= ?10)`. The `list_tasks` cursor and limit move from `?9`/`?10` to `?11`/`?12` (and `$n` likewise), so `count_tasks` binds `?1`–`?10` and `list_tasks` `?1`–`?12`.

- [ ] **Step 1: Write failing tests** (`store_matrix!`): `priority_filters_list_and_count_agree` (eight tasks across four priorities and two statuses; for each exact value and each `min_priority`, `list_tasks` ids equal the expected set and `count_tasks` equals its length), `priority_filter_with_cursor` (paging with `after` under a `min_priority` filter returns every row once), `done_newest_with_priority_filter`.
- [ ] **Step 2: Run** `cargo test --test store_tasks priority_filter`. Expected: FAIL.
- [ ] **Step 3: Implement**, renumbering binds in both statements and both backends.
- [ ] **Step 4: Run** both backends, then `cargo test --test store_tasks` and `cargo test --test store_done_ack` (other users of `TaskFilter`). Expected: PASS. If a test `EXPLAIN`s `list_tasks_sql` for the `tasks_done` index, it must still pass.
- [ ] **Step 5: Commit** `feat(store): filter tasks by priority`.

### Task 6: Store — priority first, then oldest

**Files:**
- Modify: `src/store/sqlite/autonomy.rs:87`, `src/store/postgres/autonomy.rs:93`, `src/store/sqlite/tasks.rs:756` and `:793`, `src/store/postgres/tasks.rs:795` and `:833`, `src/store/sqlite/wake_queue.rs:222`, `src/store/postgres/wake_queue.rs` (`list_queued`), the doc comments of `Store::autonomy_open_tasks`, `claim_next_task`, `claimable_tasks`, `list_queued`, `Claimable` (`src/store/tasks.rs:27`: "Oldest first" → "Highest priority first, then oldest")
- Test: `tests/store_autonomy.rs`, `tests/store_claimable.rs`, `tests/store_reservations.rs` (where `list_queued` is tested)

**Interfaces:**
- Each `ORDER BY` becomes `ORDER BY <priority_rank> DESC, <the existing keys>` (in `list_queued`, `tasks.priority` qualified as needed).

- [ ] **Step 1: Write failing tests** (`store_matrix!`): `autonomy_open_priority_then_oldest` (old normal, newer high, newest urgent, older low → urgent, high, normal, low), `claim_next_priority_then_oldest` (the claim takes the urgent one; `claimable_tasks` lists the same order), `queue_priority_then_queued` (two queued, the later urgent first), `all_normal_order_unchanged` (for each of the four, an all-normal set returns exactly the `created_at, id` / queue order).
- [ ] **Step 2: Run** the three test files filtered by `priority` and `all_normal`. Expected: FAIL (except `all_normal`, which passes before and after).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both backends; then `cargo test --test autonomy_pickup --test store_claimable --test wake_router`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(tasks): pick waiting work by priority, then age`.

### Task 7: Service — create, request, update, the urgent rule

**Files:**
- Modify: `src/service/tasks.rs` (`NewTask` `:191`, `NewRequest` `:211`, `new_task` `:1272`, `insert_above` (the new parent copies the running task's priority), `TaskError` (`UrgentHumanOnly`), new `set_priority`, `check_priority`; doc comments of `claim_next`/`claimable`), `src/ui/actions.rs` and `src/mcp/tools.rs` (construct the new fields as `None` / default for now)
- Create: `tests/task_priority.rs` (`TaskService` built over each store as `tests/store_claimable.rs` builds it; `store_matrix!`)

**Interfaces:**
- Produces: `NewTask.priority: Option<Priority>` (`None` → `Normal`; no inheritance), `NewRequest.priority: Priority`; `TaskError::UrgentHumanOnly` (message exact, mapped to an MCP invalid-params error and a UI 422 like `NotOwner`); `pub async fn set_priority(&self, by: Caller<'_>, id: TaskId, priority: Priority) -> Result<Task, TaskError>` (`Unchanged` returns the task; `Refused` re-reads: missing `NotFound`, closed `Closed`, agent and urgent involved `UrgentHumanOnly`, held before by this session `LeaseLost`, else `NotOwner`; on `Changed`, `self.changed(&task, TaskEventKind::PriorityChanged)`); `pub async fn check_priority(&self, caller: &Resolved, id: TaskId, priority: Priority) -> Result<(), TaskError>` (the same rule without writing, as `check_edit`).
- Rule: an agent caller passing `Urgent` to `create`/`request` gets `UrgentHumanOnly` before anything is written.

- [ ] **Step 1: Write failing tests:** `create_with_priority` (human urgent ok; agent high ok; agent urgent `UrgentHumanOnly`, no row), `subtask_does_not_inherit` (urgent parent, child created without priority is normal), `parent_above_takes_running_priority` (running high task with work of its own; a subtask makes a new parent, which is high), `request_with_priority` (stored on the requested task; the first message keeps its own `importance`; a duplicate request inside the window returns the existing one's priority unchanged), `set_priority_errors` (each refusal maps as listed), `check_priority_matches_set` (for each case `check_priority` refuses iff `set_priority` would).
- [ ] **Step 2: Run** `cargo test --test task_priority`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** again plus `cargo test --test wake_requests --test store_plan --test store_claimable`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(tasks): set priority on create, request and update; only the human sets urgent`.

### Task 8: Wake texts

**Files:**
- Modify: `src/service/wake/mod.rs` (`wake_text` `:2197`, `deferred_wake_text` `:2234`, `fire_pending_locked` `:796`: sort `due` by priority desc, stable, before building the text), `src/service/autonomy/text.rs` (task line; Pickup lead `:45` and its test string `:166`), `docs/superpowers/specs/2026-12-01-autonomy-design.md` is history and is not edited
- Test: unit tests in both modules, `tests/wake_new_task.rs`, `tests/wake_deferred.rs`

**Interfaces:**
- Produces: a private helper `fn task_line(id: TaskId, project: &str, extra: Option<&str>, priority: Priority) -> String` used by all three texts, so the format is one place.

- [ ] **Step 1: Write failing tests:** `normal_text_unchanged` (for every trigger, a normal task's `wake_text` equals a string literal copied from today's output), `priority_named_in_task_line` (urgent, high, low exact lines), `deferred_lists_priority_first` (three pending rows, the urgent one listed first, line `(<reason>; urgent priority)`), `autonomy_pickup_lead_names_order` (exact new lead), `autonomy_text_names_priority`; in `tests/wake_new_task.rs` `new_task_wake_names_urgent` (the bridge-side prompt of an urgent task's fan-out wake contains `(urgent priority)`).
- [ ] **Step 2: Run** `cargo test --lib wake autonomy::text` and `cargo test --test wake_new_task --test wake_deferred`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** again plus `cargo test --test autonomy_pickup --test wake_router --test wake_triggers` (they pin texts). Expected: PASS; update only pinned strings for the Pickup lead.
- [ ] **Step 5: Commit** `feat(wake): name a task's priority in wake prompts`.

### Task 9: Autonomy — urgent does not sit (gated: Q2 a)

**Files:**
- Modify: `src/service/autonomy/rules.rs` (`URGENT_SIT`), `src/service/autonomy/mod.rs` (`pickup_candidates` `:291`: the sitting threshold and the "no wake within" window are `URGENT_SIT` for an urgent task, the idle minutes otherwise; `pickup_pass` `:443`: an urgent task routes with `idle_before: now - IDLE_SETTLE`, others as today)
- Test: `tests/autonomy_pickup.rs`

- [ ] **Step 1: Write failing tests:** `urgent_offered_after_urgent_sit` (urgent task open 3 min with idle minutes 15: routed; a normal one beside it: not), `urgent_routes_to_settled_session` (session idle 1 min, past `IDLE_SETTLE`: gets the urgent task), `urgent_keeps_daily_cap` (after `max_nudges` pick ups today, not offered), `urgent_held_by_quiet_hours` (Q1 a: nothing routed in quiet hours).
- [ ] **Step 2: Run** `cargo test --test autonomy_pickup urgent`. Expected: FAIL (except the quiet hours test).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test autonomy_pickup --test autonomy_status`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(autonomy): pick up urgent tasks without waiting out the idle minutes`.

### Task 10: MCP

**Files:**
- Modify: `src/mcp/tools.rs` (`PriorityParam` beside `ImportanceParam` `:90` with `From<PriorityParam> for Priority`; `priority` on `TaskCreateParams`, `TaskRequestParams`, `TaskUpdateParams`; `priority`, `min_priority` on `TaskListParams`; `task_update_impl` `:1373`: add to the "nothing to update" check and its message, call `check_priority` with the other pre-checks before any write, then `set_priority` after the edit; descriptions of `task_list` `:557` (filters; order unchanged), `task_claim` `:624` ("the open task with the highest priority, oldest first among equals"), `fetch_inbox` `:489` (available tasks order)), `src/mcp/mod.rs` (`task_summary` `:677` and the `task_create` output `:984`: `"priority"`; `available_tasks` items)
- Test: `tests/mcp_tools.rs`

- [ ] **Step 1: Write failing tests:** `task_create_priority` (`"high"` stored and echoed; `"urgent"` refused with the exact sentence; `"p1"` refused by the schema), `task_request_priority`, `task_update_priority` (holder sets low; history has the event; a stranger refused), `task_update_urgent_refused_before_other_writes` (`title` + `priority: urgent` from an agent: title unchanged), `task_list_priority_filters`, `task_json_has_priority` (task_get, task_list, task_create, fetch_inbox `available_tasks`), `claim_next_takes_urgent_first`, `priority_param_descriptions` (exact description on all three tools), and keep `tool_schemas_have_no_identity_params` passing; tool count 22.
- [ ] **Step 2: Run** `cargo test --test mcp_tools priority`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test mcp_tools`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(mcp): task priority on create, request, update and list`.

### Task 11: `/v1/leases` (gated: Q4 a)

**Files:**
- Modify: `src/http/v1.rs` (the leases item: `"priority"`)
- Test: `tests/http_v1.rs`

- [ ] **Step 1: Write the failing test** `leases_carry_priority` (a held high task's item has `"priority": "high"`; the other fields unchanged).
- [ ] **Step 2: Run** `cargo test --test http_v1 leases`. Expected: FAIL.
- [ ] **Step 3: Implement.** The hooks ignore unknown fields (check `src/hook/mod.rs`'s lease struct derives no `deny_unknown_fields`; `cargo test --test hook` confirms).
- [ ] **Step 4: Run** `cargo test --test http_v1 --test hook`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(http): task priority in /v1/leases`.

### Task 12: Agent rules line and fixtures

**Files:**
- Modify: `src/install/instructions.md` (the exact line, after the follow-up subtask rule at `:23`), `tests/fixtures/harness/**/after*` (re-blessed)
- Test: `tests/install_claude_code.rs`, `tests/install_codex.rs`, `tests/install_opencode.rs`, `tests/cli_onboarding.rs`, `tests/mcp_tools.rs` (each compares installed text)

- [ ] **Step 1: Add the line.** Run the five test files. Expected: FAIL (fixtures differ).
- [ ] **Step 2: Re-bless:** `AXL_BLESS_FIXTURES=1 cargo test --test install_claude_code` (the only test with a bless switch; at `654c6a42` only the `tests/fixtures/harness/claude-code/*/after*` trees embed the rules: `CLAUDE.md` and `skills/axle/SKILL.md`). If another test still fails, update its expected text by hand. Review `git diff tests/fixtures`: only the one line, in every tree that embeds the rules.
- [ ] **Step 3: Run** the five files without the variable. Expected: PASS.
- [ ] **Step 4: Commit** `feat(install): tell agents to use task priority, not title prefixes`.

### Task 13: PR 1 docs, verification, PR

**Files:**
- Create: `docs/superpowers/specs/2026-12-02-task-priority-design.md`, `docs/superpowers/plans/2026-12-02-task-priority.md` (these two files)
- Modify: `docs/mcp-tools.md` (Tasks: `priority` on create/request/update, `task_list` filters, the urgent rule, `task_claim next` order, the task JSON field; `fetch_inbox` available tasks order), `docs/http-api.md` (`/v1/leases` example and field), `docs/concepts.md` ("Tasks are threads": a priority paragraph; "Claims, leases and takeover" `:243` and "Autonomy" `:457`: priority first, then oldest; urgent and quiet hours per Q1/Q2), `src/settings.rs:335` (the `work.autonomy` help text says "oldest open task": "the next open task (highest priority first)"), `docs/web-ui.md:584` (the same settings row text; the rest of `web-ui.md` waits for PR 2)

- [ ] **Step 1: Write the docs.** Every behaviour above in the user's words; no colour-only wording.
- [ ] **Step 2: Verify:** `cargo fmt --check`; `cargo clippy --all-targets --features pg-tests -- -D warnings`; `AXL_TEST_PG_URL=… cargo test --features pg-tests`. Expected: all PASS. Run a local server (`DATABASE_URL=sqlite://./axl.db cargo run -- serve`) against a copy of a real database to see the backfill apply and the server start (unverified until done).
- [ ] **Step 3: Commit** `docs(tasks): task priority`; push; open the PR (body: summary, the open-question answers used, test evidence); report it on `axl-f6aed87d` with `task_update { pr }`.

---

## PR 2 — UI

### Task 14: Card chip and Key

**Files:**
- Modify: `src/ui/views.rs` (`CardView` `:271`: `priority: &'static str`, `priority_label: Option<&'static str>`; `card` `:547` fills them), `templates/_card.html` (detailed: first in `card-chips` `:34`; compact: after the state `:4`), `templates/board.html` (Key rows), `static/app.css` (`[data-chip="priority-urgent"]` danger soft fill, `priority-high` warn soft fill, `priority-low` quiet outline, using the existing chip tokens; both themes)
- Test: `tests/ui/board.rs`

- [ ] **Step 1: Write failing tests:** `priority_chip_words` (detailed and compact: `urgent priority`, `high priority`, `low priority` with `data-chip="priority-…"`), `normal_has_no_chip`, `urgent_mail_and_priority_distinct` (a task with urgent mail and urgent priority shows both the `urgent` chip and the `urgent priority` chip, different `data-chip`), `key_lists_priority` (three Key rows with their words).
- [ ] **Step 2: Run** `cargo test --test ui board::priority`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test ui`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): priority chip on board cards`.

### Task 15: Board order

**Files:**
- Modify: `src/ui/views.rs` (`columns` `:1218`: rank by `(attention, Reverse(priority.rank()), position)`; Claimed's merge sort `:1184` stays the column order; Requested lane `:1238`: `(Reverse(rank), created_at, id)`; `shipping` `:1542` and `StageBoard::columns`: priority as the key after their own rank)
- Test: `tests/ui/board.rs`, `tests/ui/stage_board.rs`, `tests/ui/requests.rs`

- [ ] **Step 1: Write failing tests:** `column_sorts_priority_after_attention` (open column: urgent-mail normal task first, then urgent, high, normal, low), `cap_keeps_urgent_visible` (cap 2, ten normal and one urgent: the urgent one is shown), `done_column_ignores_priority`, `requested_lane_priority_first`, `shipping_priority_tiebreak`, `all_normal_board_unchanged` (an all-normal board renders the same card order as before the change).
- [ ] **Step 2: Run** the three files filtered by these names. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test ui`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): sort board columns by priority after attention`.

### Task 16: Board filter

**Files:**
- Modify: `src/ui/views.rs` (`BoardQuery` `:1023`: `priority: Option<String>`; parse to `Option<Priority>` (unknown → 400 "Priority is low, normal, high or urgent."); pass into every `TaskFilter` in `columns`, `StageBoard::load`, the done counts; `with_query`/`board_href`/`board_url` and the columns re-fetch URL carry `priority`), `templates/board.html` (a "Priority" chip row: Any, Urgent, High, Normal, Low; the current one `aria-current`)
- Test: `tests/ui/board.rs`

- [ ] **Step 1: Write failing tests:** `board_priority_filter` (`?priority=high` shows only high cards in every column, header counts match), `priority_filter_survives_expand_links`, `priority_filter_with_project`, `bad_priority_is_400`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test ui`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): filter the board by priority`.

### Task 17: Task page

**Files:**
- Modify: `src/ui/task_page.rs` (view: `priority`, `can_set_priority` = not done/cancelled), `templates/task.html` (meta line `:12`: `<span class="priority" data-priority="…">priority: high</span>`; a form: select of the four values with the current one selected and **Set priority**), `src/ui/actions.rs` (`PriorityForm { priority: String }`, `set_priority` handler: `state.tasks.set_priority(Caller::Human, id, p)`, `see_other` to the task page), `src/ui/mod.rs` (route `POST /ui/tasks/{id}/priority`)
- Test: `tests/ui/tasks.rs`, `tests/ui/history.rs`

- [ ] **Step 1: Write failing tests:** `task_page_shows_priority` (normal shown too), `human_sets_priority` (POST with CSRF changes it; the history list shows "priority changed from normal to urgent"), `set_priority_needs_csrf`, `closed_task_has_no_priority_form` and a POST to it is refused with the closed message, `bad_priority_value_refused`.
- [ ] **Step 2: Run** `cargo test --test ui tasks::priority history::priority`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test ui`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): show and set a task's priority on its page`.

### Task 18: Needs you and the New task form

**Files:**
- Modify: `src/ui/needs.rs` (`NeedCard` `:100`: `priority_label: Option<&'static str>` for cards about a task; within one kind, sort by priority desc then today's order), `templates/_needs_you.html` (the chip), `src/ui/actions.rs` (`create_task` `:172`: `priority` field, empty → `None`), the New task form template (Priority select, Normal selected)
- Test: `tests/ui/plan_gate.rs`, `tests/ui/blocked.rs`, `tests/ui/requests.rs`, `tests/ui/board.rs` (new task form)

- [ ] **Step 1: Write failing tests:** `needs_card_shows_priority` (plan card of a high task shows `high priority`; a normal one none), `needs_sorts_priority_within_kind`, `new_task_form_priority` (the select exists with Normal selected; posting `urgent` creates an urgent task).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --test ui`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): priority in Needs you and the New task form`.

### Task 19: PR 2 docs, verification, PR

**Files:**
- Modify: `docs/web-ui.md` (Board: sort, chip, filter, Key rows, New task form; Task page: priority line and form; Needs you: chip and order), `DESIGN.md` (a "Priority chips" rule beside the delivery chips `:295` and in the compact density list `:298`)

- [ ] **Step 1: Write the docs.** Screenshots in `docs/images/` are not re-shot unless a reviewer asks.
- [ ] **Step 2: Verify:** `cargo fmt --check`; clippy as above; `cargo test --features pg-tests`. Expected: PASS. Open the board in a browser against a local server in light and dark themes and on a phone width; check the chips read without colour.
- [ ] **Step 3: Commit** `docs(ui): task priority on the board and task page`; push; `gh stack` the PR on PR 1; report it on `axl-f6aed87d`.
