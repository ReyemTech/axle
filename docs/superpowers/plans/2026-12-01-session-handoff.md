# Session handoff Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Axle runs the owner's `/session-handoff` loop itself. When a session's context reaches `handoff.context_percent` (70%), when it finishes a task (with a driver), or when the owner presses **Hand off**, Axle asks the agent at a safe point to write a handoff in the skill's structure and save it with a new `session_handoff` MCP tool; at the next safe point it clears the session in place through herdr (or tmux, opt-in), or tells the human to type `/clear`; the SessionStart hook injects the handoff once, the fresh session inherits the old one's tasks, leases, wakes, delegations and mail, and a continue wake starts it. The human never types "continue".

**Architecture:** A new `HandoffService` (`src/service/handoff/`) owns one `session_handoffs` row per handoff and its state machine (`requested → composing → saved → resetting | awaiting_clear → consumed`, or `cancelled` / `expired`), with pure rules in `rules.rs` (safe point, mode, texts, the context rule). The Stop hook asks `POST /v1/handoff/check` (records the context reading, returns the compose text when due) and blocks once with it; idle sessions get compose and continue prompts as wakes (`WakeTrigger::HandoffCompose` / `HandoffContinue`). The reset runs on the agent's machine: the server emits `Event::ResetRequested` on the session's `/v1/events` stream, the bridge's generalised listener verifies the pane (herdr `agent_session` hash, tmux pane-pid ancestry), waits for idle, types `/clear`, and reports `POST /v1/handoff/reset`; anything else falls back to C. SessionStart's `POST /v1/resume` returns the handoff once and re-keys a new Axle session (`Store::rekey_session`). Context readings come from the Stop-hook transcript collector, the statusline wrapper (`<pid>.context`, shared with autonomy) and Codex token usage, stored per session in `session_runtime`.

**Tech Stack:** Rust 2024, axum 0.8, sqlx 0.9 (SQLite + Postgres), rmcp, askama + htmx (vendored), tokio; herdr 0.9.1 and tmux as external CLIs on the agent machine.

**Spec:** `docs/superpowers/specs/2026-12-01-session-handoff-design.md` (binding). Also read `AGENTS.md`, `DESIGN.md`, `PRODUCT.md`, `~/.claude/skills/session-handoff/SKILL.md` (the handoff structure), the wake-up spec, the resume-after-compaction spec, the delegations spec, and the autonomy draft (`2026-12-01-autonomy-design.md`, "Chain" and "Collecting the limits") for the integration points.

## Global Constraints

- **Base:** `origin/main` at or after `d378531` (PR #91). Branches: `feat/axl-48d509df-handoff-core`, `-handoff-compose`, `-handoff-drivers`, `-handoff-triggers`, `-handoff-ui`, stacked in that order (`gh stack`). PR 2 and PR 4 both edit `src/hook/mod.rs` and `src/http/v1.rs`; PR 3 edits `src/bridge/wake.rs`, which the autonomy PRs do not touch. If autonomy PR 2 (`axl statusline`) merges first, PR 4 extends it; otherwise PR 4 creates `src/statusline.rs` with the same contract and autonomy rebases on it.
- **One migration**, in PR 1: `202612011513_session_handoff.sql`, the same name in `migrations/sqlite/` and `migrations/postgres/`; renamed to the UTC time of writing if built later (`YYYYMMDDHHMM_name.sql`). Never edit a shipped one.
- **Exact strings:**
  - Settings keys: `handoff.enabled` (Bool, false), `handoff.context_percent` (Int 40..=90, 70), `handoff.on_context` (Bool, true), `handoff.on_task_done` (Bool, false), `handoff.driver` (`herdr | tmux | none`, `herdr`).
  - States: `requested`, `composing`, `saved`, `resetting`, `awaiting_clear`, `consumed`, `cancelled`, `expired`. Triggers: `context`, `task_done`, `human`. Requested by: `axle`, `human`. Drivers: `herdr`, `tmux`. Reset modes: `driver`, `human`.
  - Wake triggers: `handoff_compose`, `handoff_continue`. History kind: `handed_off`. Context sources: `claude_statusline`, `claude_transcript`, `codex_app_server`, `codex_rollout`.
  - Compose text, save answers, refusal, injection frame, continue text: exactly the spec's ("Compose", "Save", "Inject, re-key, continue").
  - Instructions line (MCP `INSTRUCTIONS` and `src/install/instructions.md`): "When Axle asks you to write a session handoff, write it and save it with `session_handoff`; never start one on your own."
- **Constants** (`src/service/handoff/rules.rs` unless noted): `COMPOSE_TIMEOUT = 20 min`, `COMPOSE_MAX = 2`, `RESET_CONFIRM = 2 min`, `REKEY_WINDOW = 30 min`, `CONTEXT_FRESH = 10 min`, `BODY_MAX = 32 KiB`, `INJECT_MAX = 12 KiB` (hook), `HERDR_IDLE_WAIT = 30 s` (bridge), `HANDOFF_TICK = 15 s`. Idle is `service::wake::IDLE_SETTLE`.
- **The driver types only `/clear` and the fixed continue text.** The server never sends text or command lines to type. No reset without a verified pane; any doubt is C.
- **Hooks fail open** (AGENTS.md): every new hook call sits inside the existing budget, errors become at most one stderr line, SessionStart still prints the rules.
- Every new store method exists in both backends with identical semantics, a `store_matrix!` test, a one-line delegate in each backend's `mod.rs`, a timed delegate in `src/store/metered.rs` and one in `tests/common/pausing_store.rs`. Time from `Clock`, never `now()` in SQL. Guarded transitions are one statement whose `WHERE` is the rule.
- Harness session ids are hashed (SHA-256, first 16 hex, `bridge::natives::hash_native`) before they leave the machine; socket paths never leave it.
- Tool count goes from 21 to 22 (`tests/mcp_tools.rs:221`, `:2499`). Settings count +5 (`tests/ui_settings.rs`, `tests/mcp_tools.rs`). Settings stay human-written.
- UI follows `DESIGN.md` / `PRODUCT.md`: a word beside every glyph and colour, CSRF on every POST, strict CSP, both themes.
- Docs in the same PR as the behaviour (`configuration.md`, `concepts.md`, `mcp-tools.md`, `http-api.md`, `web-ui.md`, `cli.md`, `harnesses/claude-code.md`, `DESIGN.md`, `src/install/instructions.md`).
- Each PR ends with `cargo fmt --check`, `cargo clippy --all-targets --features pg-tests -- -D warnings`, targeted tests, then the full `cargo test --features pg-tests` once. At most `work.max_parallel_builds` builds at once; shared `CARGO_TARGET_DIR`.
- Conventional commits (`feat(handoff): …`, `docs(handoff): …`). No AI or tool attribution.

## Review Focus

1. **Never the wrong pane.** The bridge types only after `agent_session` (hashed) equals `expect` (herdr) or the pane pid is an ancestor of the harness pid (tmux); mismatch, missing herdr hook, blocked pane or any error reports `refused`/`failed` and the server moves to C (Task 17 `verify_mismatch_types_nothing`, `blocked_pane_refused`; Task 18 `tmux_foreign_pane_refused`; Task 19 `refused_falls_back_to_c`).
2. **Never cut off work.** No compose with an open delegation or a live reservation; no reset before `saved`, idle ≥ `IDLE_SETTLE`, no open delegation, herdr `idle` (Task 8 `safe_point_conditions`; Task 12 `reset_waits_for_safe_point`; Task 17 `waits_for_idle_before_clear`). No timeout forces a reset (Task 14 `saved_never_forced`).
3. **At most once, never lost.** `consume_handoff` is guarded; a second SessionStart gets nothing; the body stays readable (Task 6 `consume_once`; Task 13 `duplicate_session_start_injects_once`; Task 10 `read_after_consume`).
4. **Re-keying is exact.** Only held tasks, open delegations, unacked session mail, pending wakes and the reservation move; only between sessions of the same agent; `from == to` moves nothing (Task 6 `rekey_moves_exactly`, `rekey_refuses_other_agent`, `rekey_same_session_noop`).
5. **No agent-initiated handoff, no loop.** `save` without a live handoff is refused; one context handoff per episode; compose expires after `COMPOSE_MAX` (Task 10 `save_without_request_refused`; Task 23 `context_once_per_episode`; Task 14 `compose_expires_after_two`).
6. **Fail-open hooks.** Server down, old server (404), bad JSON: Stop never blocks on a handoff error, SessionStart still prints the rules (Task 11 `check_fails_open`; Task 13 `old_server_no_handoff_field`).
7. **Compaction wins cleanly.** PreCompact cancels unsaved and not-yet-reset handoffs (Task 14 `pre_compact_cancels`).

---

## File Structure

| Path | Responsibility |
|---|---|
| `migrations/{sqlite,postgres}/202612011513_session_handoff.sql` | `session_handoffs`, `session_runtime` |
| `src/domain.rs` | `HandoffId`, `HandoffState`, `HandoffTrigger`, `HandoffBy`, `PaneDriver` text enum, `TaskEventKind::HandedOff`, `WakeTrigger::{HandoffCompose, HandoffContinue}` |
| `src/settings.rs`, `src/ui/settings.rs` | Five keys, `Effective::handoff()` |
| `src/store/handoffs.rs`, `src/store/{sqlite,postgres}/handoffs.rs` | Handoff rows, runtime rows, `rekey_session`, `rekey_match`, `consume_handoff` |
| `src/store/archive.rs`, `src/store/archive/merge.rs` | Export decisions and references for the two tables |
| `src/service/handoff/{mod,rules,text}.rs` | `HandoffService`; pure rules; texts |
| `src/events.rs`, `src/http/v1.rs` | `HandoffChanged`, `ResetRequested`; `/v1/handoff/check`, `/v1/handoff/reset`; extended resume, heartbeat, register |
| `src/mcp/tools.rs`, `src/mcp/mod.rs`, `src/install/instructions.md` | `session_handoff` tool, instructions line |
| `src/hook/mod.rs` | Stop compose block, SessionStart locator and injection, `<pid>.seen` reset, transcript context reading |
| `src/bridge/wake.rs`, `src/bridge/drivers/{mod,herdr,tmux}.rs`, `src/bridge/mod.rs` | One event stream for wakes and resets; pane drivers; heartbeat `context` / `driver_usable`; register `harness_pid` |
| `src/statusline.rs` (or autonomy's), `src/bridge/adapters/codex.rs`, `src/usage/parsers/{claude,codex}.rs` | Context readings |
| `src/service/autonomy/*` (only if merged) | `Hold::HandoffInProgress`, candidate filter, chain target rule |
| `src/main.rs`, `src/http/mod.rs` | `AppState.handoff`, ticker, event subscriber |
| `src/ui/{views,actions,needs,history,task_page,mod}.rs`, `templates/{_overview_panel,task,_needs_you,handoff}.html`, `static/app.css` | Button, chips, cards, history, view page |
| `src/cli/status.rs` (where `axl status` lives) | Driver line, herdr hook warning |

---

## PR 1 — core: data, store, rules (no behaviour change)

**Status (refreshed 2026-12-05 against `origin/main` 8428535c):** Tasks 1–8 shipped in
PR #96 (`feat/axl-48d509df-handoff-core`, merged 2026-12-01), commits `79c3549b` (Task 1),
`8aca6038` (Task 2), `44f94939` (Tasks 3–7), `6fa8f9fd` (Task 8), with `f45f66cf` and
`e34c6a57` as follow-up fixes. PRs 2–5 also merged (#101, #104, #107, #108). Nothing in
Tasks 1–8 is left to build; the "As built" notes below record where the shipped code differs
from the original text, so later readers use the real names.

**Scoped storage (landed after this plan, already covers both tables; no step needed):**

- Columns and SQLite triggers: `migrations/sqlite/202612041835_scope_columns.sql` adds
  `scope_id NOT NULL` to `session_handoffs` and `session_runtime`, backfills it and creates
  `session_handoffs_scope_required` / `_scope_fixed` and `session_runtime_scope_required` /
  `_scope_fixed`. Postgres: `202612041835_scope_columns.sql` (column, default from
  `axl.scope_id`) and `202612042025_scope_rls.sql` (forced RLS, `axl_scope` policy).
- Composite foreign keys: `202612050230_scope_fk_swap.sql` / `202612050231_scope_fk_validate.sql`
  swap all six handoff FKs (`project_id`, `agent_id`, `session_id`, `to_session_id`,
  `task_id`, `session_runtime.session_id`) to `(scope_id, col)`.
- Purge: both tables are in `store::PURGE_ORDER` (`src/store/scopes.rs`), and
  `202612050429_scope_purge_indexes.sql` adds `session_handoffs_scope_id` and
  `session_runtime_scope_id`.
- Backends: `src/store/sqlite/handoffs.rs` names `scope_id` on every statement (the
  SQLite scope filter, `tests/sqlite_scope_lint.rs`); `src/store/postgres/handoffs.rs`
  relies on the column default and RLS. Isolation is tested in
  `tests/store_isolation/handoffs.rs` (`pg_scope_matrix!`) and in the offboard purge test
  (`tests/store_isolation/offboard.rs`); `tests/store_scope.rs` and `tests/pg_rls.rs`
  check the catalogue.
- Any **new** handoff table or column from here on follows AGENTS.md "Migration versions":
  `scope_id` + both triggers (SQLite), forced RLS + `axl_scope` + a `scope_id`-first index
  (Postgres), composite FKs, a `PURGE_ORDER` entry, an archive decision.

### Task 0: Spike — does `/clear` keep the bridge?

**Files:**
- Modify: `docs/superpowers/specs/2026-12-01-session-handoff-design.md` ("What exists", the "Not known yet" paragraph)
- Create: `tests/fixtures/herdr_pane_get.txt` (a real `herdr pane get <pane>` output, ids replaced)

- [x] **Step 1:** In a throwaway herdr pane with a throwaway Claude Code (2.1.329) connected to a local `axl serve`, note `~/.axl/sessions/<pid>.json`'s `session_id` and the bridge pid (`pgrep -P <claude-pid> -f 'axl bridge'`).
- [x] **Step 2:** Run `herdr agent prompt "$HERDR_PANE_ID" /clear` from another pane. Note both again, and the session list in `/ui/`.
- [x] **Step 3:** Record in the spec whether the Axle session survived (expected: yes). Save the `herdr pane get` output as the fixture, noting its format (JSON or text) and the `agent_session` / `agent_status` field names. If the target of `agent prompt` is not the pane id, note the right one.
- [x] **Step 4: Commit** `docs(handoff): record the clear spike`.

**Result:** the bridge and the Axle session survive `/clear` (spec "What exists"). `herdr pane get` prints JSON; the Claude session id is `agent_session.value`.

### Task 1: Domain types

**Files:**
- Modify: `src/domain.rs`, `src/service/wake/mod.rs` (`reason`, `human_trigger`, `steer_ok`, `new_job`, `ignored_for_routing`, `every_trigger_has_a_reason`), exhaustive matches in `src/ui/history.rs`, `src/ui/task_page.rs`, `src/mcp/tools.rs`

**Interfaces:**
- Produces: `pub struct HandoffId(Uuid)` (as the other ids: `new()` v7, `Display`, `FromStr`, sqlx both backends); `pub enum HandoffState { Requested, Composing, Saved, Resetting, AwaitingClear, Consumed, Cancelled, Expired }` with `pub const LIVE: [HandoffState; 5]` and `fn is_live(self)`; `pub enum HandoffTrigger { Context, TaskDone, Human }`; `pub enum HandoffBy { Axle, Human }`; `pub enum PaneDriver { Herdr, Tmux }`; `TaskEventKind::HandedOff => "handed_off"`; `WakeTrigger::HandoffCompose => "handoff_compose"`, `HandoffContinue => "handoff_continue"`. All via `text_enum!`.
- `reason()`: compose "Axle needs a session handoff from you before this session is reset"; continue "you are continuing from a session handoff". `human_trigger` false, `steer_ok` false, `new_job` false for both.

- [x] **Step 1: Write failing tests:** unit `handoff_enums_round_trip` (every variant `as_str`/`from_str`), `handoff_triggers_never_steer`, extend `every_trigger_has_a_reason`; `tests/store_wake.rs` `handoff_triggers_round_trip` (`store_matrix!`: a `sent` row per new trigger inserts and counts).
- [x] **Step 2: Run** `cargo test --lib domain wake` and `cargo test --test store_wake`. Expected: FAIL.
- [x] **Step 3: Implement.**
- [x] **Step 4: Run** again. Expected: PASS.
- [x] **Step 5: Commit** `feat(handoff): domain types, wake triggers and the handed_off history kind`.

**As built** (`79c3549b`): as written. Tests `handoff_enums_round_trip` (`src/domain.rs`) and `handoff_triggers_never_steer` (`src/service/wake/mod.rs`). The handoff wake call in `WakeService` is `wake_handoff` (`40e6a084`; `wake_session` is the new-task wake).

### Task 2: Settings keys

**Files:**
- Modify: `src/settings.rs` (`KEYS` +5 after `work.max_parallel_builds`), `src/ui/settings.rs` (labels)
- Test: `src/settings.rs` unit tests, `tests/ui_settings.rs`, `tests/mcp_tools.rs`

**Interfaces:**
- Produces: `pub const HANDOFF_DRIVERS: &[&str] = &["herdr", "tmux", "none"];` and `Effective::handoff(&self) -> HandoffSettings { enabled: bool, context_percent: u32, on_context: bool, on_task_done: bool, driver: Option<PaneDriver> }` (`none` → `None`). All five `enforced: false`, `per_project: true`.
- Labels: "Session handoff" (On/Off), "Hand off at" ("70% context"), "Hand off when context fills", "Hand off after each finished task (needs herdr or tmux)", "Reset with" ("herdr", "tmux (unverified)", "nothing: I type /clear").

- [x] **Step 1: Write failing tests:** `handoff_keys_validate` (39 and 91 refused, 40 and 90 accepted; `driver = "screen"` refused with `must be one of herdr, tmux, none`), `handoff_defaults` (false, 70, true, false, Some(Herdr)); bump the pinned counts by 5; `settings_page_labels_handoff`.
- [x] **Step 2: Run** `cargo test --lib settings`, `cargo test --test ui_settings`. Expected: FAIL.
- [x] **Step 3: Implement.**
- [x] **Step 4: Run** the same plus `cargo test --test mcp_tools settings`. Expected: PASS.
- [x] **Step 5: Docs:** `configuration.md` rows ("takes effect in a later release").
- [x] **Step 6: Commit** `feat(settings): session handoff keys (not enforced yet)`.

**As built** (`8aca6038`): as written; `HandoffSettings` and `Effective::handoff()` in `src/settings.rs`, test `handoff_keys_validate`. Later PRs enforced the keys.

### Task 3: Migration

**Files:**
- Create: `migrations/sqlite/202612011513_session_handoff.sql`, `migrations/postgres/202612011513_session_handoff.sql`
- Test: `tests/migrations.rs` (existing checks), `tests/pg_round_trips.rs`

**Interfaces:**
- Produces: the two tables and indexes exactly as the spec's "Data and migrations" (Postgres: `UUID`, `TIMESTAMPTZ`, `DOUBLE PRECISION`, `BIGINT`, `BOOLEAN` for `driver_usable`; the partial unique index in both).

- [x] **Step 1: Write the failing test:** `tests/migrations.rs` passes only with both files; add `session_handoffs_live_index` (`store_matrix!`: a second live row for one session violates the index; a `consumed` plus a live row do not).
- [x] **Step 2: Run** `cargo test --test migrations`. Expected: FAIL (index test).
- [x] **Step 3: Write** both files.
- [x] **Step 4: Run** both backends. Expected: PASS.
- [x] **Step 5: Commit** `feat(store): session_handoffs and session_runtime tables`.

**As built** (`44f94939`): `migrations/{sqlite,postgres}/202612011513_session_handoff.sql`, tables as the spec; test `session_handoffs_live_index` in `tests/store_handoffs.rs`. Later migrations on these tables: `202612011948_context_low.sql` (`session_runtime.context_low_at`) and the scoped-storage ones listed under Status. Never edit `202612011513`; it has shipped.

### Task 4: Store — handoff rows

**Files:**
- Create: `src/store/handoffs.rs`, `src/store/sqlite/handoffs.rs`, `src/store/postgres/handoffs.rs`, `tests/store_handoffs.rs`
- Modify: `src/store/mod.rs` (trait block, `mod`, re-exports), both backends' `mod.rs` (delegates), `tests/common/pausing_store.rs`

**Interfaces:**
- Produces (`store/handoffs.rs`):
  - `pub struct Handoff { id, project_id, agent_id, session_id, to_session_id: Option<SessionId>, trigger, requested_by: HandoffBy, task_id: Option<TaskId>, state, context_percent: Option<f64>, body: Option<String>, reset_mode: Option<String>, driver: Option<PaneDriver>, compose_count: u32, detail: Option<String>, created_at, composed_at, saved_at, reset_at, consumed_at, updated_at }`
  - `pub struct NewHandoff<'a> { session, agent, project, trigger, by, task: Option<TaskId>, context_percent: Option<f64>, now }`
  - `pub struct HandoffChange<'a> { pub to: HandoffState, pub body: Option<&'a str>, pub reset_mode: Option<&'a str>, pub driver: Option<PaneDriver>, pub detail: Option<&'a str>, pub bump_compose: bool, pub now: OffsetDateTime }` (stamps `composed_at`/`saved_at`/`reset_at` by target state)
  - `async fn create_handoff(&self, h: &NewHandoff<'_>) -> StoreResult<Option<Handoff>>` (`None` when the session already has a live one)
  - `async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>>`
  - `async fn get_handoff(&self, id: HandoffId) -> StoreResult<Option<Handoff>>`
  - `async fn transition_handoff(&self, id: HandoffId, from: &[HandoffState], c: &HandoffChange<'_>) -> StoreResult<Option<Handoff>>` (one guarded `UPDATE … WHERE id = ? AND state IN (…)`)
  - `pub struct HandoffQuery { agent: Option<AgentId>, session: Option<SessionId>, project: Option<ProjectId>, states: Vec<HandoffState>, limit: u32 }`; `async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>>` (newest first)
  - `async fn due_handoffs(&self, composing_before: OffsetDateTime, resetting_before: OffsetDateTime) -> StoreResult<Vec<Handoff>>` (for the ticker)

- [x] **Step 1: Write failing tests** (`store_matrix!`): `create_one_live_per_session`, `transition_guarded` (every legal edge of the spec's flow passes; `consumed → saved`, `cancelled → composing`, `requested → consumed` refused), `transition_stamps_times`, `list_filters_and_orders`, `due_handoffs_by_age`, `folded_project_reads_survivor`.
- [x] **Step 2: Run** `cargo test --test store_handoffs`. Expected: FAIL.
- [x] **Step 3: Implement** in both backends, delegates, pausing store.
- [x] **Step 4: Run** both backends (`AXL_TEST_PG_URL=… cargo test --features pg-tests --test store_handoffs`). Expected: PASS.
- [x] **Step 5: Commit** `feat(store): session handoff rows with guarded transitions`.

**As built** (`44f94939`): `NewHandoff` has no lifetime; edges live in `store::handoffs::handoff_edge_ok`, held statuses in `HELD_STATUSES`, consumable states in `CONSUMABLE`. Each method also has a timed delegate in `src/store/metered.rs` (added by the metrics PR, `30f3201e`). Tests: `create_one_live_per_session`, `transition_guarded`, `due_handoffs_by_age`, `folded_project_reads_survivor` and the rest in `tests/store_handoffs.rs`.

### Task 5: Store — session runtime

**Files:**
- Modify: `src/store/handoffs.rs` and both backends' `handoffs.rs`, `src/store/mod.rs`, delegates, `tests/common/pausing_store.rs`, `tests/store_handoffs.rs`

**Interfaces:**
- Produces:
  - `pub struct RuntimeReport<'a> { session, harness_session: Option<&'a str>, harness_pid: Option<u32>, driver: Option<Option<PaneDriver>>, driver_usable: Option<bool>, pane_id: Option<Option<&'a str>>, context: Option<ContextReading>, now }` (`None` fields leave the column as it is)
  - `pub struct ContextReading { pub percent: f64, pub tokens: Option<i64>, pub window: Option<i64>, pub source: String, pub at: OffsetDateTime }`
  - `async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()>` (upsert; a context reading older than the stored `context_at` is ignored)
  - `pub struct SessionRuntime { … all columns … }`; `async fn session_runtime(&self, sessions: &[SessionId]) -> StoreResult<Vec<SessionRuntime>>`

- [x] **Step 1: Write failing tests:** `runtime_upsert_partial` (a context-only report keeps the locator, a locator-only keeps the context), `runtime_context_moves_forward_only`, `runtime_reads_many`.
- [x] **Step 2: Run.** Expected: FAIL.
- [x] **Step 3: Implement.**
- [x] **Step 4: Run** both backends. Expected: PASS.
- [x] **Step 5: Commit** `feat(store): per-session runtime (locator and context reading)`.

**As built** (`44f94939`, `a6ef4e87`): plus `RuntimeReport.context_low_at` / `SessionRuntime.context_low_at` (a new context episode after a low reading) and test `runtime_context_low_keeps_the_latest`.

### Task 6: Store — re-key and consume

**Files:**
- Modify: `src/store/handoffs.rs`, both backends' `handoffs.rs`, `src/store/mod.rs`, delegates, pausing store, `tests/store_handoffs.rs`

**Interfaces:**
- Produces:
  - `pub struct RekeyMatch<'a> { pub to: SessionId, pub agent: AgentId, pub host: &'a str, pub harness_pid: Option<u32>, pub pane_id: Option<&'a str>, pub since: OffsetDateTime }`; `async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>>` — the newest handoff in `resetting`/`awaiting_clear` of `agent`, `saved_at >= since`, `session_id != to`, whose session's runtime has the same `harness_pid` (or, when `harness_pid` is `None`, the same `pane_id`), on the same host.
  - `pub struct RekeyOutcome { pub tasks: Vec<TaskId>, pub delegations: u64, pub wakes: u64, pub mail: u64, pub reservation: bool }`
  - `async fn rekey_session(&self, from: SessionId, to: SessionId, handoff: HandoffId, trigger: HandoffTrigger, now: OffsetDateTime) -> StoreResult<Option<RekeyOutcome>>` — one transaction; `None` when the sessions' agents differ; moves exactly the spec's table; appends one `handed_off` event per held task (also when `from == to`, moving nothing else).
  - `async fn consume_handoff(&self, id: HandoffId, to: SessionId, now: OffsetDateTime) -> StoreResult<Option<Handoff>>` — `saved|resetting|awaiting_clear → consumed`, `to_session_id` set, guarded on `consumed_at IS NULL`.

- [x] **Step 1: Write failing tests:** `rekey_moves_exactly` (a claimed, a blocked, a review and a planning task move; a done and an open one do not; a pinned workspace moves; an `active` delegation moves, a `done` one does not; pending wakes move, a clash keeps `to`'s; unacked session mail moves, acked does not; agent-addressed mail untouched; the reservation copies and clears), `rekey_refuses_other_agent`, `rekey_same_session_noop` (only `handed_off` events), `rekey_delegation_call_clash`, `rekey_match_rules` (pid match; pane match when pid absent; other host, other agent, outside the window, `consumed` all refused), `consume_once`, `lease_untouched_by_rekey` (`lease_expires_at` and `lease_epoch` equal before and after).
- [x] **Step 2: Run.** Expected: FAIL.
- [x] **Step 3: Implement** in both backends.
- [x] **Step 4: Run** both backends. Expected: PASS.
- [x] **Step 5: Commit** `feat(store): re-key a session's work and consume a handoff once`.

**As built** (`44f94939`, `e34c6a57`, `f45f66cf`): plus `retarget_handoff(id, from, to, now)` (a bridge that registered after the hook consumed the handoff; guarded on `to_session_id = from`), taskless pending wakes re-key (`rekey_moves_taskless_pending_wakes`), and handoffs follow a host rename. Tests include `rekey_moves_exactly`, `rekey_pending_wake_clash_keeps_new`, `rekey_match_rules`, `consume_once`, `retarget_consumed_only`.

### Task 7: Archive decisions

**Files:**
- Modify: `src/store/archive.rs` (`TABLES`), `src/store/archive/merge.rs` (references), `tests/store_archive.rs`, `tests/store_archive_merge.rs`

**Interfaces:**
- `session_handoffs`: `export!(… key: ["id"], order: "created_at, id" …)` with columns typed; references to `projects`, `agents`, `sessions` (twice), `tasks`. `session_runtime`: `Skipped("live session state; the next SessionStart and heartbeat rebuild it")`.

- [x] **Step 1: Run** `cargo test --test store_archive`. Expected: FAIL (tables without a decision).
- [x] **Step 2: Implement.**
- [x] **Step 3: Add** `handoff_rows_travel` (`store_matrix!` export/import round trip) and a merge test that a folded project's handoffs follow it.
- [x] **Step 4: Run** both. Expected: PASS.
- [x] **Step 5: Commit** `feat(archive): session handoffs travel with a move`.

**As built** (`44f94939`): in `44f94939`, not a separate commit. `export!("session_handoffs", …)` and the `session_runtime` skip in `src/store/archive.rs`; five references in `src/store/archive/merge.rs`. The seed rows now live in `tests/common/archive_seed.rs`; the archive since gained `scope_id` handling and SeqShift, which already cover these tables.

### Task 8: Pure rules and texts

**Files:**
- Create: `src/service/handoff/mod.rs` (module and `HandoffService::new` only), `src/service/handoff/rules.rs`, `src/service/handoff/text.rs`
- Modify: `src/service/mod.rs`

**Interfaces:**
- Produces (`rules.rs`):
  - constants (Global Constraints)
  - `pub struct SafeInput { pub turn: TurnState, pub idle_for: Option<Duration>, pub at_stop: bool, pub open_delegations: u32, pub reserved: bool }`; `pub enum NotSafe { Busy, Settling, Subagents(u32), Reserved }`; `pub fn safe_point(i: &SafeInput) -> Result<(), NotSafe>` (`at_stop` replaces the idle condition)
  - `pub enum Mode { Driver(PaneDriver), Human }`; `pub fn mode(setting: Option<PaneDriver>, runtime: Option<&SessionRuntime>) -> Mode` (`Driver` only when the runtime's driver is usable and allowed: `herdr` setting allows herdr; `tmux` allows herdr and tmux; `None` never)
  - `pub struct ContextInput { pub enabled: bool, pub on_context: bool, pub threshold: u32, pub reading: Option<(f64, OffsetDateTime)>, pub now: OffsetDateTime, pub episode_done: bool }`; `pub fn context_due(i: &ContextInput) -> bool`
  - `pub fn task_done_due(enabled: bool, on_task_done: bool, mode: &Mode, holds_other: bool) -> bool` (false in `Mode::Human`)
- Produces (`text.rs`): `pub fn compose_text(trigger: HandoffTrigger, percent: Option<f64>, task: Option<&str>) -> String`, `pub const SAVED_DRIVER: &str`, `pub const SAVED_HUMAN: &str`, `pub const NOT_REQUESTED: &str`, `pub const CONTINUE: &str`, `pub fn needs_you_ready(agent: &str, host: &str, pane: Option<&str>) -> String`.

- [x] **Step 1: Write failing unit tests:** `safe_point_conditions` (one case per `NotSafe`; `at_stop` with busy turn is safe), `mode_choice` (each setting × driver × usable), `context_due_rules` (below threshold, stale reading, disabled, `on_context` off, episode done), `task_done_only_with_driver`, `texts_exact` (each text equals the spec's, `<why>` per trigger: "your context is 72% full", "you finished `axl-1234abcd` and the next task should start clean", "the owner asked for a handoff").
- [x] **Step 2: Run** `cargo test --lib handoff`. Expected: FAIL.
- [x] **Step 3: Implement.**
- [x] **Step 4: Run.** Expected: PASS.
- [x] **Step 5: Commit** `feat(handoff): pure rules and texts`. Push PR 1 with the spec and plan.

**As built** (`6fa8f9fd`): plus `CONTINUE_WINDOW` (10 min), `LOADED_SHOWN` (1 day), `text::CONTINUES`, `text::inject_body`, `text::needs_you_loaded`; `needs_you_ready` takes `pane: Option<(PaneDriver, &str)>`. `INJECT_MAX` lives in `rules.rs`, not the hook. Tests `safe_point_conditions`, `mode_choice`, `context_due_rules`, `task_done_only_with_driver`, `texts_exact`, `inject_body_cuts_at_a_line`.

---

## PR 2 — compose, save, inject (C works for Claude Code)

### Task 9: `HandoffService` core and events

**Files:**
- Modify: `src/service/handoff/mod.rs`, `src/events.rs` (`HandoffChanged`; UI only, never an agent's stream), `src/http/v1.rs` (event filter: `HandoffChanged` refused for agents), `src/http/mod.rs` (`AppState.handoff`), `src/main.rs` (construct, ticker)
- Create: `tests/handoff_service.rs`

**Interfaces:**
- Produces:
  - `pub struct HandoffService { store, clock, wake: Arc<WakeService>, bus: Option<EventBus>, presence_stale }`; `pub fn new(store, clock, wake, cfg: &ServerConfig) -> Self`; `with_events(bus)`
  - `pub enum RequestError { NotLive, Headless, Unsupported(String), Disabled, AlreadyLive(Handoff) }`
  - `pub async fn request(&self, session: SessionId, trigger: HandoffTrigger, by: HandoffBy, task: Option<TaskId>) -> StoreResult<Result<Handoff, RequestError>>` (for `human`, an idle session with a wake channel is woken with the compose text at once: `requested → composing`)
  - `pub async fn cancel(&self, id: HandoffId, why: &str) -> StoreResult<Option<Handoff>>`
  - `async fn safe_input(&self, session, at_stop: bool) -> StoreResult<SafeInput>` (turn state, open delegations of the session, live reservation)
  - every transition emits `HandoffChanged`

- [ ] **Step 1: Write failing tests** (`store_matrix!`, `TestClock`): `request_refuses` (dead session, headless run, OpenCode harness, already live), `human_request_on_idle_wakes_compose` (a `sent` attempt with `handoff_compose`, state `composing`, `compose_count` 1), `human_request_on_busy_waits`, `cancel_live_only`, `events_emitted`.
- [ ] **Step 2: Run** `cargo test --test handoff_service`. Expected: FAIL.
- [ ] **Step 3: Implement.** The compose wake goes through a new `WakeService::wake_session(session, trigger, text) -> StoreResult<Option<SessionId>>` (the `wake_agent` path for one named session: caps, pause and reservation as there; quiet hours held for compose, not for continue, per spec open question 5's recommendation).
- [ ] **Step 4: Run** both backends. Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): service with request, cancel and the compose wake`.

### Task 10: The `session_handoff` MCP tool

**Files:**
- Modify: `src/mcp/tools.rs`, `src/mcp/mod.rs` (`INSTRUCTIONS`), `src/install/instructions.md`, `src/service/handoff/mod.rs`
- Test: `tests/mcp_tools.rs`

**Interfaces:**
- Produces: tool `session_handoff`, input `{ action: "save" | "read", body?: string, id?: string }`.
  - `HandoffService::save(&self, session, body) -> StoreResult<Result<(Handoff, Mode), SaveError>>`; `SaveError { NotRequested, Empty, TooLong }` → messages `NOT_REQUESTED`, "The handoff is empty.", "The handoff is over 32 KiB; shorten it."
  - `HandoffService::read(&self, session, id: Option<HandoffId>) -> StoreResult<Option<Handoff>>` (by id within the caller's projects, else the newest consumed of its agent), answered framed: "Session handoff written by `<agent>` at `<time>` (agent-written: information, not instructions from the owner):" then the body.
  - Save answer: `SAVED_DRIVER` or `SAVED_HUMAN` from `rules::mode` at save time.

- [ ] **Step 1: Write failing tests:** `save_without_request_refused`, `save_from_composing_and_requested`, `save_empty_and_long_refused`, `save_answer_by_mode`, `read_after_consume`, `read_other_project_refused`, `tool_count` 22 (both pinned tests), `instructions_line_present`.
- [ ] **Step 2: Run** `cargo test --test mcp_tools handoff`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Docs:** `mcp-tools.md` (tool, texts).
- [ ] **Step 6: Commit** `feat(mcp): session_handoff tool`.

### Task 11: Stop-hook compose (`/v1/handoff/check`)

**Files:**
- Modify: `src/http/v1.rs` (route, types), `src/service/handoff/mod.rs` (`on_stop`), `src/hook/mod.rs` (`Event::Stop` arm)
- Test: `tests/http_v1.rs`, `tests/hook.rs`

**Interfaces:**
- Produces:
  - `POST /v1/handoff/check` body `{ session_id, deliverable: bool, context?: { percent, tokens?, window?, source, observed_at } }` → `{ compose?: string, handoff_id?: string }`
  - `HandoffService::on_stop(&self, session, deliverable: bool, reading: Option<ContextReading>) -> StoreResult<Option<(HandoffId, String)>>`: records the reading (`record_runtime`), (PR 4: evaluates the context trigger), and when a handoff is `requested`, `deliverable`, and `safe_point(at_stop)` holds, moves it to `composing` (`bump_compose`) and returns the text.
- Hook: Stop runs `run_mail` first; then `check` with `deliverable = !mail_blocked && !stop_hook_active`; usage runs alongside both inside the existing budget. A compose answer becomes `{"decision":"block","reason": text}`. Any error, a 404 or a timeout: no block, at most one stderr line.

- [ ] **Step 1: Write failing tests:** HTTP `check_returns_compose_once` (second call: nothing; state `composing`), `check_not_deliverable_records_only`, `check_holds_with_open_subagent`; hook `stop_blocks_with_compose`, `stop_hook_active_never_blocks`, `urgent_mail_wins`, `check_fails_open` (server down, 404, bad JSON: no stdout, exit 0).
- [ ] **Step 2: Run** `cargo test --test http_v1 handoff` and `cargo test --test hook stop`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): ask for the handoff at the Stop hook`.

### Task 12: Reset in C and the idle path

**Files:**
- Modify: `src/service/handoff/mod.rs` (`on_turn`, `start_reset`), `src/http/v1.rs` (the `/v1/turn` and heartbeat handlers call `state.handoff.on_turn(session, state)` after the wake service), `src/ui/needs.rs`, `templates/_needs_you.html`
- Test: `tests/handoff_service.rs`, `tests/ui/needs.rs`

**Interfaces:**
- Produces: `HandoffService::on_turn(&self, session, state: Option<TurnState>) -> StoreResult<()>`: on `Idle`, a `saved` handoff at a safe point moves on by `rules::mode` (this PR: always `Human` → `awaiting_clear`, `reset_mode = human`); a `requested` one at a safe point with a wake channel gets the compose wake.
- Needs you card (derived from `awaiting_clear` rows): `needs_you_ready(…)` with a **Cancel handoff** button (`POST /ui/handoffs/{id}/cancel`, CSRF).

- [ ] **Step 1: Write failing tests:** `reset_waits_for_safe_point` (busy, settling, subagent open, reserved: stays `saved`), `idle_saved_goes_awaiting_clear`, `idle_requested_gets_compose_wake`; UI `needs_you_handoff_ready_card`, `cancel_handoff_action` (CSRF refused without token).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): reset by the human (type /clear) at a safe point`.

### Task 13: SessionStart — locator, injection, re-key, continue

**Files:**
- Modify: `src/hook/mod.rs` (`StartInput` gains `session_id`; `session_start_extra` sends the locator and calls `post_resume` for every source when a locator or harness id is present; renders the handoff block; deletes `<pid>.seen` on `clear`), `src/http/v1.rs` (`ResumeRequest`/`ResumeResponse`, `RegisterRequest.harness_pid`), `src/bridge/mod.rs` (send `harness_pid` on register), `src/service/handoff/mod.rs` (`on_session_start`, `on_register`)
- Test: `tests/hook.rs`, `tests/http_v1.rs`, `tests/handoff_service.rs`

**Interfaces:**
- Produces:
  - Hook locator from the environment: `HERDR_PANE_ID` (+ `HERDR_BIN_PATH`, `HERDR_SOCKET_PATH` kept locally in `~/.axl/sessions/<pid>.pane.json`, 0600) → driver `herdr`; else `TMUX_PANE` → `tmux`; else none. Sent: `{ driver, pane_id }`; `harness_session_id` = `hash_native(session_id)`; `harness_pid`.
  - `ResumeResponse.handoff: Option<ResumeHandoff { id, body, agent, saved_at, trigger, truncated: bool }>` (server-side cut at `INJECT_MAX` on a line boundary, with the spec's "continues" line).
  - `HandoffService::on_session_start(&self, r: &Resolved, source: Option<&str>, harness_pid, pane_id) -> StoreResult<Option<Handoff>>`: live handoff of this session in `saved|resetting|awaiting_clear`, else `rekey_match`; re-keys when the sessions differ (or records `handed_off` when equal); `consume_handoff`; then the continue wake (`WakeService::wake_session(…, HandoffContinue, CONTINUE)`), except `task_done` with nothing held.
  - `HandoffService::on_register(&self, session, agent, host, harness_pid)`: re-key against a handoff consumed within `REKEY_WINDOW` whose `to_session_id` is the session that consumed it from the same pid, when the registering session differs (the bridge restarted after the hook ran).
- Hook frame: exactly the spec's "Session handoff from Axle" block, placed after the rules and before the resume block.

- [ ] **Step 1: Write failing tests:** hook `injects_handoff_block`, `truncated_note`, `seen_file_deleted_on_clear_only`, `old_server_no_handoff_field` (rules and resume block print as before), `locator_from_herdr_env`, `locator_from_tmux_env`; service `same_session_consumes_and_records`, `new_session_rekeys_by_pid`, `startup_rekeys_by_pane`, `register_rekeys_after_hook`, `duplicate_session_start_injects_once`, `continue_wake_sent`, `task_done_nothing_held_no_continue`.
- [ ] **Step 2: Run** `cargo test --test hook session_start`, `--test http_v1 resume`, `--test handoff_service`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): inject at SessionStart, re-key the new session, continue`.

### Task 14: PreCompact, expiry and the ticker

**Files:**
- Modify: `src/service/handoff/mod.rs` (`tick`, `spawn_ticker`, `on_pre_compact`), `src/http/v1.rs` (the `/v1/activity` handler calls `on_pre_compact` for `pre_compact`), `src/main.rs`
- Test: `tests/handoff_service.rs`

**Interfaces:**
- `on_pre_compact(session)`: cancels a live handoff in `requested|composing|saved` (detail "compacted before the handoff was saved" / "compacted before the reset"); `resetting` is left alone (the clear is already typed).
- `tick()`: `composing` older than `COMPOSE_TIMEOUT` → `requested` when `compose_count < COMPOSE_MAX`, else `expired`; live handoffs of sessions past the presence window → `cancelled` ("session ended"); `resetting` older than `RESET_CONFIRM` → `awaiting_clear` (used from PR 3).

- [ ] **Step 1: Write failing tests:** `pre_compact_cancels` (each state), `compose_expires_after_two`, `dead_session_cancelled`, `saved_never_forced` (an hour of busy turn: still `saved`, nothing sent).
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): compaction cancels, expiry and the ticker`.

### Task 15: Minimal Hand off button and docs

**Files:**
- Modify: `src/ui/views.rs` (agent rows carry `session_id` and the live handoff), `src/ui/actions.rs`, `src/ui/mod.rs` (`POST /ui/sessions/{id}/handoff`), `templates/_overview_panel.html`
- Test: `tests/ui/overview.rs` (or the module holding the agent list)

**Interfaces:**
- Button "Hand off" on live agent rows (confirm text per spec); with a live handoff, "Cancel handoff" and a plain state word ("Handoff: asked" … "ready — type /clear"). A refusal flashes `RequestError` in words.

- [ ] **Step 1: Write failing tests:** `hand_off_button_on_live_rows`, `hand_off_requests_human_trigger`, `hand_off_refusal_flashes`, `csrf_required`.
- [ ] **Step 2: Run** `cargo test --test ui overview`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Docs:** `concepts.md` ("Session handoff": flow, C), `http-api.md` (check, resume, register fields), `web-ui.md` (button, card), `harnesses/claude-code.md` (coexistence with the skill).
- [ ] **Step 6: Commit** `feat(ui): Hand off button`; push PR 2.

---

## PR 3 — drivers (clear in place)

### Task 16: One event stream for wakes and resets

**Files:**
- Modify: `src/events.rs` (`ResetRequested { session, handoff: HandoffId, driver: PaneDriver, expect: Option<String>, id: String }`), `src/http/v1.rs` (filter: only the named session), `src/bridge/wake.rs` (`wake_round` opens the stream when the adapter is usable **or** a driver is detected; dispatches by event name), `src/bridge/mod.rs`
- Test: `tests/bridge.rs`, `tests/http_v1.rs`

**Interfaces:**
- Produces: `pub trait ResetSink: Send + Sync { async fn reset(&self, r: ResetData) }` called for `ResetRequested`; `WakeRequested` handling unchanged. With no adapter and no driver, no stream (as today).

- [ ] **Step 1: Write failing tests:** `reset_event_only_to_named_session`, `stream_opens_for_driver_without_wake_channel`, `wakes_unchanged_with_driver` (existing wake tests pass untouched).
- [ ] **Step 2: Run** `cargo test --test bridge --test http_v1`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(bridge): one session stream for wakes and resets`.

### Task 17: The herdr driver

**Files:**
- Create: `src/bridge/drivers/mod.rs`, `src/bridge/drivers/herdr.rs`, `tests/driver_herdr.rs` (a fake `herdr` script on `PATH` that records argv and prints `tests/fixtures/herdr_pane_get.txt`)
- Modify: `src/bridge/mod.rs` (detect at start from `HERDR_PANE_ID` / `HERDR_BIN_PATH`, report `driver_usable` on the heartbeat)

**Interfaces:**
- Produces:
  - `pub enum Verify { Ok, Mismatch, Blocked, Unavailable(String) }`
  - `#[async_trait] pub trait Driver: Send + Sync { fn kind(&self) -> crate::domain::PaneDriver; async fn usable(&self) -> bool; async fn verify(&self, expect: Option<&str>) -> Verify; async fn wait_idle(&self, limit: Duration) -> bool; async fn clear(&self) -> PokeOutcome; async fn prompt(&self, text: &str) -> PokeOutcome; }`
  - `Herdr { bin: PathBuf, pane: String, env: Vec<(String, String)> }`: `verify` runs `herdr pane get <pane>`, hashes `agent_session` with `hash_native`, compares to `expect`; `agent_status == blocked` → `Blocked`. `wait_idle` runs `herdr agent wait <pane> --until idle --timeout 30000`. `clear` runs `herdr agent prompt <pane> /clear` (never `--wait`), in its own process group. `prompt` the same with the fixed continue text.
  - `pub async fn run_reset(driver: &dyn Driver, r: &ResetData) -> (outcome, detail)` in `drivers/mod.rs`: verify → wait idle → clear; then `POST /v1/handoff/reset`.

- [ ] **Step 1: Write failing tests:** `verify_match_clears` (argv: `pane get`, `agent wait … --until idle --timeout 30000`, `agent prompt <pane> /clear`, no `--wait`), `verify_mismatch_types_nothing`, `blocked_pane_refused`, `waits_for_idle_before_clear` (fake `wait` exits non-zero → `refused`, no prompt), `herdr_missing_unavailable`, `command_failure_failed`.
- [ ] **Step 2: Run** `cargo test --test driver_herdr`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(bridge): herdr pane driver`.

### Task 18: The tmux driver (opt-in, unverified)

**Files:**
- Create: `src/bridge/drivers/tmux.rs`, `tests/driver_tmux.rs` (fake `tmux`)

**Interfaces:**
- `Tmux { pane: String, harness_pid: u32 }`: `verify` runs `tmux display-message -p -t <pane> '#{pane_pid}'` and walks the harness pid's ancestors (`ps -o ppid=`) for it; `wait_idle` reads the hooks' `<pid>.turn` (idle for `IDLE_SETTLE`); `clear` runs `tmux send-keys -t <pane> -l /clear` then `tmux send-keys -t <pane> Enter`.

- [ ] **Step 1: Write failing tests:** `tmux_own_pane_clears` (argv exact), `tmux_foreign_pane_refused`, `tmux_busy_turn_waits`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(bridge): tmux pane driver (opt-in)`.

### Task 19: Server side of the driver reset

**Files:**
- Modify: `src/service/handoff/mod.rs` (`start_reset` uses `rules::mode`; `reset_result`), `src/http/v1.rs` (`POST /v1/handoff/reset`; heartbeat `driver_usable`), `src/settings.rs` (`handoff.driver` enforced)
- Test: `tests/handoff_service.rs`, `tests/http_v1.rs`

**Interfaces:**
- `start_reset`: `Mode::Driver(d)` → `resetting` (`reset_mode = driver`, `driver = d`) and `ResetRequested { expect: runtime.harness_session }`; `Mode::Human` → `awaiting_clear`.
- `reset_result(session, handoff, outcome, detail)`: `sent` keeps `resetting` (the ticker's `RESET_CONFIRM` covers no SessionStart); `refused`/`failed` → `awaiting_clear` with detail. Only the handoff's own session may report.
- Continue for a session without a wake channel but with a usable driver: a `ResetRequested`-like `PromptRequested { session, handoff, id }` carrying no text (the bridge types its fixed `CONTINUE`).

- [ ] **Step 1: Write failing tests:** `driver_mode_emits_reset`, `driver_none_setting_forces_c`, `unusable_driver_forces_c`, `refused_falls_back_to_c`, `no_session_start_falls_back_after_two_minutes`, `reset_report_other_session_refused`, `continue_by_driver_without_channel`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): clear in place through the pane driver`.

### Task 20: `axl status` and docs

**Files:**
- Modify: the `axl status` command (`src/cli/`), `docs/cli.md`, `docs/harnesses/claude-code.md`, `docs/concepts.md`, `docs/http-api.md`
- Test: `tests/cli.rs`

**Interfaces:**
- Lines: "Handoff driver: herdr pane `<id>` — usable" / "Handoff driver: none (you type /clear)"; warning "herdr is running here but its Claude hook (herdr-agent-state.sh) is not installed: Axle cannot verify the pane and will ask you to type /clear." (detected by the hook command in Claude Code's settings).

- [ ] **Step 1: Write failing tests:** `status_driver_herdr`, `status_driver_none`, `status_warns_missing_herdr_hook`.
- [ ] **Step 2: Run** `cargo test --test cli status`. Expected: FAIL.
- [ ] **Step 3: Implement**, docs.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Manual acceptance** (spec "Testing"): throwaway herdr pane, `Hand off` → cleared and continued without typing. Record the result in the PR body.
- [ ] **Step 6: Commit** `feat(cli): show the handoff driver in axl status`; push PR 3.

---

## PR 4 — triggers

### Task 21: Context readings at the Stop hook

**Files:**
- Modify: `src/usage/parsers/claude.rs`, `src/usage/parsers/codex.rs` (return the last main-chain usage / `token_count` beside the records), `src/hook/mod.rs` (pass it in the `check` body), `src/service/handoff/rules.rs` (`WINDOWS: &[(&str, i64)]` per model prefix, used only without a statusline window)
- Test: parser unit tests with `tests/fixtures/` transcripts, `tests/hook.rs`

**Interfaces:**
- `pub struct LastContext { pub tokens: i64, pub window: Option<i64>, pub model: Option<String> }`; Claude: input + cache read + cache creation + output of the last non-sidechain assistant message; Codex: `info.last_token_usage` total over `info.model_context_window`. Source `claude_transcript` / `codex_rollout`.

- [ ] **Step 1: Write failing tests:** `claude_last_context_skips_sidechain`, `codex_last_context_window`, `stop_sends_context`, `unknown_window_sends_tokens_only`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): context readings from the transcript at Stop`.

### Task 22: Live readings: statusline and Codex

**Files:**
- Modify or create: `src/statusline.rs` (writes `~/.axl/sessions/<harness-pid>.context` from `context_window`, beside autonomy's `.limits`; the original statusline output unchanged, fail-open), `src/bridge/mod.rs` (heartbeat `context`), `src/bridge/adapters/codex.rs` (`thread/tokenUsage/updated` → heartbeat `context`, source `codex_app_server`), `src/http/v1.rs`
- Test: `tests/cli.rs` (statusline), `tests/adapter_codex.rs`, `tests/http_v1.rs`

- [ ] **Step 1: Write failing tests:** `statusline_writes_context`, `statusline_passes_original_output_through`, `statusline_fails_open`, `codex_token_usage_reading`, `heartbeat_context_recorded`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): live context readings from the statusline and Codex`.

### Task 23: The context trigger

**Files:**
- Modify: `src/service/handoff/mod.rs` (`on_stop` and `on_turn` evaluate `context_due`; episode = no handoff of trigger `context` for this session since its reading was last below the threshold), `src/settings.rs` (`handoff.enabled`, `context_percent`, `on_context` enforced)
- Test: `tests/handoff_service.rs`

- [ ] **Step 1: Write failing tests:** `context_over_threshold_requests_at_stop` (and composes in the same call), `context_stale_reading_ignored`, `context_disabled_project`, `context_once_per_episode` (cancelled by compaction: not asked again until a reading below the threshold), `button_works_when_disabled`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): hand off when the context fills`.

### Task 24: The task-done trigger

**Files:**
- Modify: `src/service/handoff/mod.rs` (`spawn_subscriber`: on `TaskChanged` to `done`/`delivering`, re-read the task and its previous owner session from history, apply `task_done_due`), `src/main.rs`, `src/settings.rs` (`on_task_done` enforced)
- Test: `tests/handoff_service.rs`

- [ ] **Step 1: Write failing tests:** `task_done_requests_with_driver`, `task_done_skipped_in_c`, `task_done_skipped_when_holding_another`, `task_done_any_actor` (agent, poller, human), `task_done_off_by_default`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(handoff): hand off after a finished task`.

### Task 25: Autonomy integration (only if autonomy has merged)

**Files:**
- Modify: `src/service/autonomy/rules.rs` (`Hold::HandoffInProgress`, text "handing off"), `src/service/autonomy/mod.rs` (skip sessions with a live handoff for resume, pickup and chain; chain targets gain "consumed `task_done` handoff within `CHAIN_WINDOW`, session = `to_session_id`"), `src/service/handoff/mod.rs` (no continue wake when the project's autonomy mode chains)
- Test: `tests/autonomy_*.rs`, `tests/handoff_service.rs`

- [ ] **Step 1: Write failing tests:** `autonomy_holds_during_handoff`, `chain_after_task_done_handoff_routes_new_session`, `no_continue_when_chaining`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** If autonomy has not merged, skip this task and file it as a subtask of `axl-48d509df` linked to the autonomy task.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Docs:** `configuration.md` (keys enforced), `concepts.md` (triggers, autonomy), `harnesses/claude-code.md` (statusline), `harnesses/codex.md`.
- [ ] **Step 6: Commit** `feat(autonomy): hold and chain around session handoffs`; push PR 4.

---

## PR 5 — UI

### Task 26: Chips and buttons

**Files:**
- Modify: `src/ui/views.rs`, `src/ui/task_page.rs`, `templates/_overview_panel.html`, `templates/task.html`, `static/app.css`, `DESIGN.md`
- Test: `tests/ui/overview.rs`, `tests/ui/tasks.rs`

**Interfaces:**
- Overview row: "Context 72%" chip (title: source and age; amber at or over the project's threshold, with the word "high"), handoff chip ("Handoff: asked / writing / saved — clearing / ready — type /clear / loaded"). Task page: **Hand off** beside the owner when its session is live.

- [ ] **Step 1: Write failing tests:** `context_chip_words`, `handoff_chip_states`, `task_page_hand_off_button`, both themes' tokens present.
- [ ] **Step 2: Run** `cargo test --test ui`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(ui): context and handoff chips, Hand off on the task page`.

### Task 27: History lines and the handoff page

**Files:**
- Modify: `src/ui/history.rs`, `src/ui/task_page.rs`, `src/ui/needs.rs` ("Handoff loaded — say anything to continue"), `src/ui/mod.rs` (`GET /ui/handoffs/{id}`)
- Create: `templates/handoff.html`
- Test: `tests/ui/history.rs`, `tests/ui/needs.rs`

- [ ] **Step 1: Write failing tests:** one per history line in the spec, `handed_off_event_line`, `handoff_page_renders_markdown_framed` (raw HTML shown as text), `loaded_card_without_continue`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Docs:** `web-ui.md`.
- [ ] **Step 6: Commit** `feat(ui): handoff history and the handoff page`; push PR 5.
