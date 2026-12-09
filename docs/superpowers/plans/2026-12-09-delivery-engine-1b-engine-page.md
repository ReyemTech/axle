# Delivery engine DE 1b: the Engine page (Health tab). Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new top-bar tab, **Engine** (`/ui/engine`), whose Health tab shows whether the
shadow engine runs, its reconcile timing, the work queue, per-repo observe results,
failures by class over a window, and each credential's budget use, live.

**Architecture:** The figures that describe shared work are read from the store: the queue
(`engine_work`), snapshots (`pr_snapshots`) and one new scoped table, `engine_observations`,
with one row per finished work item, written by the observer and pruned with the engine log.
The figures that describe this process (whether it runs the engine, start time, last
reconcile, the transport's budget counters) live in memory in an `EngineRuntime` handle on
`AppState`, which `ShadowEngine::from_state` attaches to. A service,
`service::engine_health`, joins both into one view model; `src/ui/engine.rs` renders it and
re-renders on a new `engine` hint on `/ui/live`.

**Tech Stack:** Rust 2024, axum, askama, htmx + SSE extension (vendored), sqlx 0.9 (SQLite
and Postgres), `time`.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md`, §9 "The Engine
page" (added with this plan), plus §1–§3 and call 7 (log growth and retention). Builds on the
DE 1/8 plan, `docs/superpowers/plans/2026-12-09-delivery-engine-1-skeleton.md`.

**Branch:** `feat/axl-34a9697e-engine-page`, stacked on `feat/axl-2ccf8181-engine-skeleton`
(PR #260). Restack with `gh stack rebase` while #260 is open; never rebase onto `main`.

## Decisions

| Figure | Where it comes from | Why |
|---|---|---|
| Engine on/off, reconcile interval, retention | `ServerConfig` (+ `state.github`) | Config already |
| Started at, last reconcile (time, repo count) | `EngineRuntime` (memory) | A process fact. The reconcile runs at start, so it is set within seconds of a restart. Under HS only the leader reconciles, and each replica's page says "this server" |
| Budget per credential (spent, reserved, share, window reset, backoff) | `EngineRuntime` → `Transport` (memory) | The counters are the transport's own; each replica has its own transport. Persisting them would be a write per request. DE 2/8 (credentials) changes what a credential is, so persistence, if needed, is designed there |
| Queue (queued, leased, retrying, lease expired) | `engine_work` | Persisted already |
| Snapshot count per repo (open, total) | `pr_snapshots` | Persisted already |
| Last observe per repo (when, took, PRs read, truncated, outcome) | **new** `engine_observations` | Today it exists only in a log line, and a `Done` deletes the queue row. Persisted, it survives a restart and reads the same on every replica |
| Failures by class over 1 h / 24 h / 7 d | **new** `engine_observations` | Same; the queue only keeps the latest error of a row still queued |
| Rotation cursor | Not shown | In memory in `GithubForge`; the per-repo "truncated" note says the repo is rotating |

- **Scope:** the UI is served per `AppState`, and each `AppState` is bound to one scope
  (`docs/architecture.md`, "Extension points"). The page reads `state.store` (scoped, RLS on
  Postgres) and `state.engine` (attached by that scope's `ShadowEngine`), so it can only show
  the viewer's scope. The new store reads get `pg_scope_matrix!` isolation tests.
- **Nav:** always shown, after **Metrics**. With the engine off it shows how to turn it on.
- **Tabs:** only Health now. The tab strip renders from `ENGINE_TABS` and is hidden while
  it has one entry; DE 3/8 adds Activity (`/ui/engine/activity`) and Shadow
  (`/ui/engine/shadow`) as one line each.
- **Live:** one `Event::EngineActivity { enqueued, finished, failed }` per shadow tick that did
  anything (at most one per tick, so a few per reconcile), mapped to the SSE frame `engine`.
  The panel also re-fetches every 30 s so "3m ago" stays true.
- **Not in DE 1b:** a `/v1` JSON endpoint and Prometheus gauges (§9's metrics bullet). Both can
  reuse `service::engine_health` later.

## Wireframe (Health tab)

```
ENGINE                                   (tab strip hidden until Activity and Shadow exist)

 Engine  shadow · reading only │ Reconcile  every 10m · last 3m ago (4 repos) · next in 7m
 Started  2h ago on this server │ Log kept  30 days

 WORK QUEUE                         2 queued · 1 leased · 1 retrying · 0 lease expired
 Repo or PR      Reason     State          Attempts  Not before          Last error
 acme/web        reconcile  leased         0         lease until 09:05
 acme/api #42    nudge      queued         0         due now
 acme/infra      reconcile  [retrying]     3         in 12m              [missing_permission] the
                                                                         credential lacks a
                                                                         permission: pull_requests=read
 acme/old        reconcile  [lease expired] 1        lease ran out 2m ago

 REPOS
 Repo        Last observe        Took   PRs read  Snapshots         Note
 acme/web    3m ago · ok         1.2s   14        14 open of 31
 acme/api    3m ago · ok         4.8s   100       100 open of 140   [truncated] more open PRs than
                                                                    one pass reads; rotating
 acme/infra  15m ago · [failed]  0.3s   0         0 open of 0       missing_permission
 acme/docs   never               —      —         0 open of 0       waiting for the first reconcile
 acme/gone   2d ago · ok         0.9s   3         0 open of 3       no longer read (no stages or GitHub off)

 FAILURES  [Last hour] [Last 24 hours] [Last 7 days]          3 of 212 observes failed
 Class               Count
 missing_permission  2
 budget_capped       1

 BUDGET  this server, current window
 Credential            API      Window resets  Share               Spent  Reserved  Left  Backoff
 env:AXL_GITHUB_TOKEN  GraphQL  in 41m         200 (20% of 1000)   37     1         162   none
 env:AXL_GITHUB_TOKEN  REST     in 41m         900 (20% of 4500)   12     0         888   none
```

`[...]` is a text chip (`.chip`, warn or danger by `data-chip`); every chip is a word.
Empty states:

- **Off, nothing stored:** "Engine: off". One paragraph: "The delivery engine is off. Set
  `AXL_ENGINE_SHADOW=true` (it needs `AXL_GITHUB_TOKEN`) and restart: it then reads your
  repos' pull requests and stores snapshots, and changes nothing." No other sections.
- **Off or not running, rows stored:** the status line, the note "Not running. Showing what
  it stored before.", and the persisted sections. No Budget section.
- **On, not running:** "Engine: on, not running: no GitHub read token (`AXL_GITHUB_TOKEN`)".
- **Running, empty queue:** "Queue empty. Next reconcile in 7m."
- **No repos:** "No repo is read yet: a project needs delivery stages, GitHub on and a repo."
- **No failures:** "No failures in the last 24 hours (212 observes)."

## Global Constraints

- Store recipe (AGENTS.md): trait method in `src/store/mod.rs`; shared types in
  `src/store/engine.rs` (re-exported from `store`); bodies in
  `src/store/{sqlite,postgres}/engine.rs`; a one-line delegate in each backend's `mod.rs`; a
  one-line timed delegate in `src/store/metered.rs`; a delegate in
  `tests/common/pausing_store.rs`. Every new store behaviour gets a `store_matrix!` test.
- Migration: one file name in both `migrations/sqlite/` and `migrations/postgres/`,
  `YYYYMMDDHHMM_engine_observations.sql`, stamped with the UTC time you write it and later
  than `202612092216` (this plan says `202612092300`; use your real stamp). No foreign keys.
- New scoped table: `scope_id NOT NULL`; SQLite triggers `engine_observations_scope_required`
  and `engine_observations_scope_fixed`; Postgres `DEFAULT axl_current_scope()`, `ENABLE` +
  `FORCE ROW LEVEL SECURITY`, the `axl_scope` policy, an index led by `scope_id`; add it to
  `store::PURGE_ORDER` (`src/store/scopes.rs`) and to `src/store/archive.rs` as
  `Decision::Skipped("operational log, rebuilt by the next observes")`.
- SQLite SQL binds the scope as `?1` and filters every table reference;
  `tests/sqlite_scope_lint.rs` stays green. Time comes from `Clock`, never `now()` in SQL.
- No token text in any column, log line or page. `ObserveError` never carries one; the
  stored `error` is cut to `OBSERVATION_ERROR_MAX = 500` characters (on a char boundary).
- The shadow engine still writes no task, message, note, mark or action, and sends no forge
  write. It now writes `engine_work`, `pr_snapshots` and `engine_observations`.
- UI: `DESIGN.md` and `PRODUCT.md`. No glyph or colour alone (every chip is a word); tabular
  numerals; mono only for machine identifiers (credential labels, error classes); light and
  dark through existing tokens; no new colours; no JS beyond htmx; tables reuse
  `.usage-table`, the window control reuses `.segmented`, status uses `.counters`.
- Retention: `AXL_ENGINE_LOG_RETENTION_DAYS` (default 30, `0` keeps forever) now also prunes
  `engine_observations` by `finished_at`, in `ENGINE_PRUNE_BATCH` (5 000) batches.
- Builds: use the shared `CARGO_TARGET_DIR`, run targeted test binaries, no `cargo clean`.
- Commits: conventional (`feat:`, `test:`, `docs:`), no AI attribution.

## Review Focus

1. **The engine is off but rows remain from an earlier run.** The page shows them under
   "Not running. Showing what it stored before.", not the bare off state (Task 6, Task 7).
2. **A worker died holding a lease.** A leased row whose `lease_until <= now` reads
   "lease expired", never "leased" (Task 6).
3. **A long or odd error message.** The stored `error` is at most 500 characters and the
   page escapes it (askama escapes by default; Task 1 pins the cut, Task 7 pins escaping).
4. **A repo that stopped qualifying, or was never observed.** Both still get a row, with
   "no longer read" or "never" (Task 6).
5. **Window edges and past `not_before`.** An observation at exactly `now - window` counts;
   a `not_before` in the past reads "due now", never "in -3m" (Task 1, Task 6).

---

### Task 1: The observation log (migration, write, latest, tally, prune)

**Files:**
- Create: `migrations/sqlite/202612092300_engine_observations.sql`,
  `migrations/postgres/202612092300_engine_observations.sql`
- Modify: `src/store/engine.rs`, `src/store/mod.rs`, `src/store/{sqlite,postgres}/engine.rs`,
  `src/store/{sqlite,postgres}/mod.rs`, `src/store/metered.rs`,
  `tests/common/pausing_store.rs`, `src/store/scopes.rs` (`PURGE_ORDER`),
  `src/store/archive.rs`, `src/delivery/engine/shadow.rs` (`prune_once` loop condition),
  `docs/configuration.md`
- Test: `tests/store_engine.rs`, `tests/store_isolation/engine.rs`, `tests/engine_shadow.rs`
  (`prune_once_uses_retention`)

**Interfaces:**
- Produces (in `src/store/engine.rs`):
  - `pub const OBSERVATION_ERROR_MAX: usize = 500;`
  - `pub enum ObserveOutcome { Ok, Failed }` with `as_str()` (`"ok"`, `"failed"`),
    `FromStr`, `Display`, like `WorkReason`.
  - `pub struct NewEngineObservation<'a> { key: &'a PrKey, reason: WorkReason, attempt: i64,
    started_at: OffsetDateTime, finished_at: OffsetDateTime, duration_ms: i64,
    outcome: ObserveOutcome, error_class: Option<&'a str>, error: Option<&'a str>,
    prs_read: i64, written: i64, truncated: bool }` (all fields `pub`).
  - `pub struct EngineObservation { id: Uuid, key: PrKey, reason: WorkReason, attempt: i64,
    started_at, finished_at: OffsetDateTime, duration_ms: i64, outcome: ObserveOutcome,
    error_class: Option<String>, error: Option<String>, prs_read: i64, written: i64,
    truncated: bool }` (`Debug, Clone, PartialEq, Eq`).
  - `pub struct ObservationTally { outcome: ObserveOutcome, error_class: Option<String>,
    count: i64 }`.
  - `EnginePruned` gains `pub observations: u64`.
- Produces (trait `Store`):
  - `async fn record_engine_observation(&self, o: &NewEngineObservation<'_>) -> StoreResult<()>;`
    inserts one row with a new `Uuid`; cuts `error` to `OBSERVATION_ERROR_MAX` chars.
  - `async fn latest_engine_observations(&self) -> StoreResult<Vec<EngineObservation>>;` the
    newest row (by `finished_at`, then `id`) per `(forge, host, repo_path)` among rows with
    `number = REPO_WORK`, ordered by `repo_path`. Use `ROW_NUMBER() OVER (PARTITION BY …)` in
    both backends.
  - `async fn engine_observation_tally(&self, since: OffsetDateTime) -> StoreResult<Vec<ObservationTally>>;`
    rows with `finished_at >= since`, grouped by `(outcome, error_class)`, ordered by count
    descending then `error_class`.
  - `prune_engine_log` also deletes up to `batch` `engine_observations` rows with
    `finished_at < before`.

- [ ] **Step 1: Write the failing store tests** in `tests/store_engine.rs`:

```rust
store_matrix!(observations_record_and_latest_per_repo, |store: Arc<dyn Store>| async move {
    // web: two repo-level rows (older ok at T0, newer failed at T0+5m) and one PR row at T0+9m;
    // api: one ok row at T0+1m, truncated, prs_read 100.
    // latest_engine_observations() == [api row, web failed row] (ordered by repo_path,
    // PR-level row ignored); fields round-trip, including error_class
    // Some("missing_permission"), reason, attempt, duration_ms and truncated.
});
store_matrix!(observation_tally_counts_since, |store: Arc<dyn Store>| async move {
    // ok at T0-2h, failed missing_permission at T0-1h (exactly the edge), failed
    // budget_capped twice at T0-10m, ok at T0-5m.
    // tally(T0 - 1h) == [(Failed, Some("budget_capped"), 2), (Failed,
    // Some("missing_permission"), 1), (Ok, None, 1)]
});
store_matrix!(observation_error_is_truncated, |store: Arc<dyn Store>| async move {
    // error = "é".repeat(2000) → stored error.chars().count() == OBSERVATION_ERROR_MAX
});
store_matrix!(prune_drops_old_observations, |store: Arc<dyn Store>| async move {
    // rows at T0-31d and T0-1d; prune_engine_log(T0-30d, ENGINE_PRUNE_BATCH)
    // → observations == 1; the T0-1d row is still in latest_engine_observations()
});
```

  And in `tests/store_isolation/engine.rs`, `pg_scope_matrix!(scope_isolation_engine_observations, …)`:
  A records a row; B's `latest_engine_observations()` and `engine_observation_tally(T0 - 1d)`
  are empty; B's prune deletes 0 of A's rows.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test --test store_engine observation`
Expected: compile error (`record_engine_observation` not found).

- [ ] **Step 3: Write the migrations.** SQLite columns: `scope_id TEXT NOT NULL DEFAULT ''`,
  `id TEXT PRIMARY KEY`, `forge`, `host`, `repo_path` (`TEXT NOT NULL`),
  `number INTEGER NOT NULL`, `reason TEXT NOT NULL CHECK (reason IN ('reconcile','nudge'))`,
  `attempt INTEGER NOT NULL`, `started_at`, `finished_at` (`TEXT NOT NULL`),
  `duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0)`,
  `outcome TEXT NOT NULL CHECK (outcome IN ('ok','failed'))`, `error_class TEXT`,
  `error TEXT`, `prs_read`, `written` (`INTEGER NOT NULL DEFAULT 0`),
  `truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0,1))`. Indexes
  `engine_observations_repo (scope_id, forge, host, repo_path, number, finished_at)` and
  `engine_observations_finished (scope_id, finished_at)`. The two triggers. Postgres: the
  same columns with the types `engine_work` uses in
  `migrations/postgres/202612092000_delivery_engine.sql` (uuid, timestamptz, boolean), the
  same indexes, RLS and policy.

- [ ] **Step 4: Implement the types and the three methods plus the prune change** in both
  backends, the delegates, `PURGE_ORDER`, the archive `TableSpec`, and `prune_once`'s loop
  (stop when all three counts are below the batch).

- [ ] **Step 5: Run the tests**

Run: `cargo test --test store_engine && cargo test --test engine_shadow prune && cargo test --test migrations && cargo test --test store_scope && cargo test --test sqlite_scope_lint && cargo test --test store_archive`
Expected: PASS. With Postgres:
`AXL_TEST_PG_URL=… cargo test --features pg-tests --test store_engine --test store_isolation --test pg_rls`.

- [ ] **Step 6: Docs.** In `docs/configuration.md`: `AXL_ENGINE_SHADOW` "writes only
  `pr_snapshots`, its observe log (`engine_observations`) and its own work queue";
  `AXL_ENGINE_LOG_RETENTION_DAYS` "Days of engine snapshots, actions and observe log kept".
  `grep -rn engine_actions docs/` and add `engine_observations` wherever the engine tables are
  listed (for example `docs/architecture.md`).

- [ ] **Step 7: Commit**

```bash
git add migrations src/store tests/store_engine.rs tests/store_isolation/engine.rs tests/common/pausing_store.rs tests/engine_shadow.rs src/delivery/engine/shadow.rs docs
git commit -m "feat: add the engine observation log"
```

---

### Task 2: Store reads for the queue and snapshot counts

**Files:**
- Modify: the same store files as Task 1 (no migration).
- Test: `tests/store_engine.rs`, `tests/store_isolation/engine.rs`

**Interfaces:**
- Produces (in `src/store/engine.rs`): `pub struct RepoSnapshotCount { forge: String,
  host: String, repo_path: String, total: i64, open: i64 }` (`pub` fields).
- Produces (trait `Store`):
  - `async fn list_engine_work(&self, limit: u32) -> StoreResult<Vec<EngineWork>>;` leased
    rows first, then by `not_before`, `repo_path`, `number`; at most `limit`.
  - `async fn engine_snapshot_counts(&self) -> StoreResult<Vec<RepoSnapshotCount>>;` one row
    per `(forge, host, repo_path)` in `pr_snapshots`, `open` counting `state = 'open'`,
    ordered by `repo_path`.

- [ ] **Step 1: Write the failing tests**

```rust
store_matrix!(list_engine_work_orders_leased_first, |store: Arc<dyn Store>| async move {
    // enqueue a (not_before T0+1m), b (T0), c (T0-1m); claim at T0 (leases c).
    // list_engine_work(10) keys == [c, b, a]; list_engine_work(2).len() == 2
});
store_matrix!(snapshot_counts_per_repo, |store: Arc<dyn Store>| async move {
    // web: #1 open, #2 merged, #3 open; api: #9 closed
    // == [api {total 1, open 0}, web {total 3, open 2}]
});
```

  `pg_scope_matrix!(scope_isolation_engine_health_reads, …)`: A enqueues and snapshots; B's
  `list_engine_work(10)` and `engine_snapshot_counts()` are empty.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --test store_engine list_engine_work snapshot_counts`
Expected: compile error.

- [ ] **Step 3: Implement** both methods in both backends with all delegates.

- [ ] **Step 4: Run**

Run: `cargo test --test store_engine && cargo test --test sqlite_scope_lint`
Expected: PASS (and the Postgres line from Task 1 when available).

- [ ] **Step 5: Commit** `git commit -m "feat: read the engine queue and snapshot counts"`

---

### Task 3: The observer records one observation per finished item

**Files:**
- Modify: `src/delivery/engine/observe.rs`
- Test: `tests/engine_observe.rs`

**Interfaces:**
- Consumes: `Store::record_engine_observation`, `NewEngineObservation`, `ObserveOutcome`
  (Task 1).
- Produces: `ItemReport` gains `pub read: usize` (snapshots returned by the forge, open read
  plus one-by-one reads, before the store's stale check).

- [ ] **Step 1: Write the failing tests** in `tests/engine_observe.rs`, reusing its
  `FakeForge` and `project` helper:

```rust
store_matrix!(observer_records_ok_observation, |store: Arc<dyn Store>| async move {
    // repo acme/web returns 2 open snapshots, truncated = true; reconcile + drain
    // latest_engine_observations() has one row: outcome Ok, prs_read 2, written 2,
    // truncated true, reason Reconcile, attempt 0, error_class None, finished_at == clock now
});
store_matrix!(observer_records_failed_observation, |store: Arc<dyn Store>| async move {
    // acme/web → Err(MissingPermission { permission: Some("pull_requests=read") }); drain
    // row: outcome Failed, error_class Some("missing_permission"), error contains
    // "pull_requests=read", prs_read 0; a second drain after not_before records attempt 1
});
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --test engine_observe observer_records`
Expected: FAIL (no rows).

- [ ] **Step 3: Implement.** In `run_and_finish`: take `started_at = clock.now()` and a
  `std::time::Instant` before `run`; after `finish_engine_work` (whatever it returned), call
  `record_engine_observation` with `attempt = work.attempts`, the report's
  `read`/`written`/`truncated` on success (zeros and `false` on failure), and the class and
  message the failure path already computes. A failed record is logged
  (`engine: record observation: {e}`) and does not change the return value. No record when
  the claimed item has no lease token. Update the module and `ShadowEngine` doc comments to
  name `engine_observations`.

- [ ] **Step 4: Run**

Run: `cargo test --test engine_observe && cargo test --test engine_shadow`
Expected: PASS (`shadow_tick_writes_only_snapshots` still passes: its table list has no
`engine_observations`).

- [ ] **Step 5: Commit** `git commit -m "feat: record each engine observe in the log"`

---

### Task 4: The in-memory runtime status (budget view, `EngineRuntime`, attach)

**Files:**
- Create: `src/delivery/engine/status.rs`
- Modify: `src/delivery/engine/mod.rs` (`pub mod status;`),
  `src/delivery/engine/github/transport.rs`, `src/delivery/engine/github/mod.rs`,
  `src/delivery/engine/shadow.rs`, `src/http/mod.rs` (`AppState`)
- Test: unit tests in `transport.rs`; `tests/engine_shadow.rs`

**Interfaces:**
- Produces (`src/delivery/engine/status.rs`):
  - `pub struct ShareView { pub api: &'static str /* "graphql" | "rest" */, pub percent: u8,
    pub window_reset: Option<OffsetDateTime>, pub window_start: Option<u32>,
    pub share: Option<u32> /* window_start * percent / 100 */, pub spent: u32,
    pub reserved: u32 }`
  - `pub struct CredentialBudget { pub credential: String, pub shares: Vec<ShareView>,
    pub backoff: Option<(&'static str /* error class */, OffsetDateTime)> }`
  - `pub trait BudgetSource: Send + Sync { fn budgets(&self) -> Vec<CredentialBudget>; }`
  - `pub struct ReconcileMark { pub at: OffsetDateTime, pub repos: usize }`
  - `pub struct RuntimeView { pub started_at: OffsetDateTime, pub host: String,
    pub last_reconcile: Option<ReconcileMark>, pub budgets: Vec<CredentialBudget> }`
  - `#[derive(Clone, Default)] pub struct EngineRuntime` (an `Arc<Mutex<Option<…>>>` inside)
    with `pub fn attach(&self, started_at: OffsetDateTime, host: String,
    source: Arc<dyn BudgetSource>)`, `pub fn note_reconcile(&self, at: OffsetDateTime,
    repos: usize)` (no-op before `attach`), `pub fn view(&self) -> Option<RuntimeView>`
    (`None` before `attach`; reads budgets from the source at call time).
- Produces: `ShareBudget::view(&self, api: &'static str) -> ShareView`;
  `Transport::budget(&self) -> (Vec<ShareView>, Option<(&'static str, OffsetDateTime)>)`
  (GraphQL then REST, only the shares that exist; the backoff only while its `until` is in
  the future by the transport's clock); `impl BudgetSource for GithubForge` (one
  `CredentialBudget` with `credential_label()`).
- Produces: `AppState.engine: crate::delivery::engine::status::EngineRuntime`, default in
  `AppState::new` (and in any other constructor the compiler finds).
- `ShadowEngine::from_state` keeps the forge as `Arc<GithubForge>`, calls
  `state.engine.attach(clock.now(), host, forge.clone())` on its `Some` path only, and keeps a
  clone of `state.engine`. `tick_once` calls `note_reconcile(now, n)` after a successful
  `enqueue_reconcile`.

- [ ] **Step 1: Write the failing tests**

```rust
// transport.rs tests
#[test]
fn share_view_reports_spent_reserved_and_share() {
    let mut b = ShareBudget::new(20);
    let reset = T0 + Duration::minutes(30);
    b.observe(1000, reset);
    b.spend(5);
    b.reserve(T0).unwrap();
    let v = b.view("graphql");
    assert_eq!((v.share, v.spent, v.reserved, v.window_reset), (Some(200), 5, 1, Some(reset)));
    assert_eq!(ShareBudget::new(20).view("rest").share, None);
}
```

```rust
// tests/engine_shadow.rs
#[tokio::test]
async fn shadow_attaches_runtime_and_notes_reconcile() {
    // fx(&[("AXL_ENGINE_SHADOW", "true")], &["acme/web"]); f.state.engine.view() is None
    // before from_state; after from_state it is Some with started_at == T0 and no reconcile.
    // Stub one page with rateLimit remaining 1000; tick_once(true).
    // view.last_reconcile == Some(ReconcileMark { at: T0, repos: 1 });
    // view.budgets[0].credential == "env:AXL_GITHUB_TOKEN";
    // the graphql share: window_start == Some(1000), share == Some(200), spent >= 1, reserved == 0
}
#[tokio::test]
async fn shadow_off_leaves_runtime_detached() {
    // fx(&[], …): from_state is None and f.state.engine.view() is None
}
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --lib share_view && cargo test --test engine_shadow runtime`
Expected: compile errors.

- [ ] **Step 3: Implement** the module, the views, the `AppState` field and the shadow wiring.

- [ ] **Step 4: Run**

Run: `cargo test --lib engine && cargo test --test engine_shadow`
Expected: PASS.

- [ ] **Step 5: Commit** `git commit -m "feat: expose the engine's runtime status and budget use"`

---

### Task 5: The `engine` live hint

**Files:**
- Modify: `src/events.rs`, `src/ui/views.rs` (`task_frames`), `src/http/v1.rs` (agent
  filter), `src/delivery/engine/shadow.rs`
- Test: `src/events.rs` unit tests; `tests/engine_shadow.rs`; `tests/ui/engine.rs`
  (create, with `mod engine;` in `tests/ui/main.rs`)

**Interfaces:**
- Produces: `Event::EngineActivity { enqueued: usize, finished: usize, failed: usize }`,
  declared before `SettingsChanged` (which stays last); `name()` `"EngineActivity"`;
  `project_id()` `None`; `/v1/events` never sends it to an agent (add it to the `Ok(false)`
  arm in `v1.rs`); `live_frames` maps it to `vec![("engine", PING)]`.
- `ShadowEngine` keeps `state.bus.clone()`; at the end of `tick_once`, when the report is not
  `ShadowReport::default()`, it emits `EngineActivity` with the report's three counts.

- [ ] **Step 1: Write the failing tests**

```rust
// src/events.rs tests
#[test]
fn engine_activity_round_trips_and_has_no_project() {
    let e = Event::EngineActivity { enqueued: 2, finished: 1, failed: 1 };
    let back = Event::from_outbox("EngineActivity", serde_json::to_value(&e).unwrap()).unwrap();
    assert_eq!(back, e); // or match the fields if Event is not PartialEq
    assert_eq!(e.project_id(), None);
}
```

```rust
// tests/ui/engine.rs
#[tokio::test]
async fn engine_activity_is_an_engine_frame() {
    let app = app().await;
    let e = axle::events::Event::EngineActivity { enqueued: 1, finished: 1, failed: 0 };
    let frames = axle::ui::views::live_frames(&app.state, &e).await;
    assert_eq!(frames.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["engine"]);
}
```

```rust
// tests/engine_shadow.rs
#[tokio::test]
async fn shadow_tick_emits_one_activity_event() {
    // subscribe to f.state.bus before tick_once(true) with one repo; exactly one
    // EngineActivity { enqueued: 1, finished: 1, failed: 0 } arrives; a second tick_once(false)
    // with nothing due emits nothing (try_recv is Empty)
}
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --lib engine_activity && cargo test --test ui engine && cargo test --test engine_shadow activity`
Expected: compile errors.

- [ ] **Step 3: Implement** the variant, its arms (every exhaustive `match` the compiler
  names), the frame and the emit.

- [ ] **Step 4: Run**

Run: `cargo test --lib events && cargo test --test ui live engine && cargo test --test engine_shadow`
Expected: PASS.

- [ ] **Step 5: Commit** `git commit -m "feat: send an engine hint to open UI pages"`

---

### Task 6: The health service

**Files:**
- Create: `src/service/engine_health.rs` (and `pub mod engine_health;` in `src/service/mod.rs`)
- Test: `tests/engine_health.rs` (new binary, `#[macro_use] mod common;`)

**Interfaces:**
- Consumes: Tasks 1, 2, 4; `queue::qualifying_repos`; `github::github_host`.
- Produces:
  - `pub const ENGINE_QUEUE_LIMIT: u32 = 200;`
  - `pub enum HealthWindow { Hour, Day, Week }` with `parse(&str) -> Option<Self>` (`"1h"`,
    `"24h"`, `"7d"`), `as_str()`, `duration()`, `label()` ("last hour", "last 24 hours",
    "last 7 days"), `Default` = `Day`, and `ALL: [HealthWindow; 3]`.
  - `pub enum EngineMode { Off, NotRunning { reason: &'static str }, Running }`. `Off` when
    `!config.engine_shadow`; `NotRunning` when on and `runtime.view()` is `None`, with reason
    `"no GitHub read token (AXL_GITHUB_TOKEN)"` when `!has_github`, else
    `"not started in this process"`; `Running` otherwise.
  - `pub enum QueueState { Queued, Leased, Retrying, LeaseExpired }` with `label()`
    ("queued", "leased", "retrying", "lease expired"): leased with `lease_until > now` →
    `Leased`; leased otherwise → `LeaseExpired`; queued with `attempts > 0` → `Retrying`;
    else `Queued`.
  - `pub struct QueueRow { pub target: String /* "acme/web" or "acme/web #7" */,
    pub pr_url: Option<String> /* only forge "github", host "github.com", number > 0 */,
    pub reason: WorkReason, pub state: QueueState, pub attempts: i64,
    pub not_before: OffsetDateTime, pub lease_until: Option<OffsetDateTime>,
    pub error_class: Option<String>, pub error: Option<String> }`
  - `pub struct QueueCounts { pub queued, pub leased, pub retrying, pub lease_expired: usize }`
  - `pub enum RepoNote { None, Never, Truncated, Failed(String), NoLongerRead }` (first
    match wins in this order: not qualifying → `NoLongerRead`; no observation → `Never`;
    failed → `Failed(class)`; truncated → `Truncated`).
  - `pub struct RepoRow { pub repo: String, pub last: Option<EngineObservation>,
    pub snapshots_open: i64, pub snapshots_total: i64, pub note: RepoNote }` — one per
    repo in the union of qualifying repos, `latest_engine_observations()` and
    `engine_snapshot_counts()`, keyed by `(forge, host, repo_path)`, ordered by path.
  - `pub struct EngineHealth { pub now: OffsetDateTime, pub mode: EngineMode,
    pub reconcile: std::time::Duration, pub retention_days: u32,
    pub runtime: Option<RuntimeView>, pub queue: Vec<QueueRow>, pub queue_counts: QueueCounts,
    pub queue_capped: bool /* len == ENGINE_QUEUE_LIMIT */, pub repos: Vec<RepoRow>,
    pub window: HealthWindow, pub observes: i64 /* all rows in window */,
    pub failures: Vec<(String, i64)> /* failed rows by class, None class as "unknown" */,
    pub has_stored: bool /* queue, repos or observes non-empty */ }`
  - `pub async fn health(store: &dyn Store, config: &ServerConfig, has_github: bool,
    runtime: &EngineRuntime, window: HealthWindow, now: OffsetDateTime)
    -> StoreResult<EngineHealth>`. The qualifying-repo host is `runtime.view()`'s `host`, else
    `github_host(&config.github.api_url)`.

- [ ] **Step 1: Write the failing tests** (`store_matrix!`, store seeded directly):

```rust
store_matrix!(health_off_with_nothing_stored, …);      // mode Off, has_stored false, all lists empty
store_matrix!(health_not_running_names_the_token, …);  // engine_shadow on, has_github false →
                                                       // NotRunning { reason contains "AXL_GITHUB_TOKEN" }
store_matrix!(health_classifies_queue_rows, …);
// rows: queued (attempts 0), retrying (finish Retry once), leased (claimed, lease_until > now),
// lease expired (claimed at T0-10m with WORK_LEASE, now T0) → states and counts match;
// a retrying row's error_class/error come through; target "acme/api #42" with
// pr_url Some("https://github.com/acme/api/pull/42")
store_matrix!(health_joins_repos, …);
// qualifying acme/docs never observed → Never; acme/web observed ok, 2 open of 3 → None note;
// acme/api truncated → Truncated; acme/infra failed missing_permission → Failed(..);
// acme/gone observed but not qualifying → NoLongerRead; ordered by path
store_matrix!(health_window_counts_failures, …);
// observations at now-1h (failed budget_capped, exactly on the edge), now-2h (failed
// missing_permission), now-5m (ok): Hour → observes 2, failures [("budget_capped", 1)];
// Day → observes 3, two failure classes
```

  Plus a unit test in the module: `HealthWindow::parse` accepts the three words and rejects
  `"5m"` and `""`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --test engine_health`
Expected: compile error.

- [ ] **Step 3: Implement** `health` and the types. All "now" comparisons use the `now`
  argument.

- [ ] **Step 4: Run**

Run: `cargo test --test engine_health && cargo test --lib engine_health`
Expected: PASS.

- [ ] **Step 5: Commit** `git commit -m "feat: assemble the engine health view"`

---

### Task 7: The Engine page and its Health tab

**Files:**
- Create: `src/ui/engine.rs`, `templates/engine.html`, `templates/_engine_health.html`
- Modify: `src/ui/mod.rs` (`mod engine;`, routes), `templates/base.html` (nav link after
  Metrics), `static/app.css` (an `/* Engine page */` block), `docs/web-ui.md`
- Test: `tests/ui/engine.rs`

**Interfaces:**
- Consumes: `service::engine_health::{health, HealthWindow, EngineHealth, …}` (Task 6),
  `views::ago`, `views::html`, `UiError::BadRequest`.
- Produces:
  - Routes (signed-in router): `GET /ui/engine` → `engine::engine_page` (full page,
    `nav: "engine"`); `GET /ui/engine/health/panel` → `engine::health_panel` (the
    `_engine_health.html` fragment). Both take `Query<EngineQuery { window: Option<String> }>`;
    a value `HealthWindow::parse` rejects → `UiError::BadRequest("Window must be 1h, 24h or 7d.")`.
  - `const ENGINE_TABS: &[(&str, &str, &str)] = &[("health", "Health", "/ui/engine")];` the
    strip renders as `<nav class="segmented" aria-label="Engine views">` only when
    `ENGINE_TABS.len() > 1`.
  - Template helpers on the page struct: `ago(t)`, `until(t)` ("in 4m"; "due now" when
    `t <= now`), `took(ms)` ("0.3s", "1m 4s"), `every(duration)` ("10m").
  - The panel wrapper in `engine.html`:
    `<section id="engine-health" hx-get="/ui/engine/health/panel?window={{ window }}" hx-trigger="sse:engine delay:500ms, every 30s" hx-swap="innerHTML">`.

  Copy and structure follow the wireframe and empty states above: status as `.counters`
  ("Engine", "Reconcile", "Started", "Log kept"); sections with `.section-head` titles "Work
  queue", "Repos", "Failures", "Budget"; tables in `.usage-scroll` + `.usage-table`, numbers in
  `.num`; chips `<span class="chip" data-chip="…">word</span>` with `data-chip` values
  `retrying`, `lease-expired`, `truncated` (warn, the default chip style), `failed` (danger,
  added to the `urgent`/`blocked` selector), and `quiet` for `queued`/`leased`/`ok` (added to
  the `blocked-by` quiet-outline selector). Credential labels and error classes in mono. The
  window control is `.segmented` links `?window=1h|24h|7d` with `aria-current="page"` on the
  selected one. Budget rows: "Left" = `share - spent - reserved` floored at 0, "none" when the
  share is unknown; the section is omitted unless `mode` is `Running`.

- [ ] **Step 1: Write the failing UI tests** in `tests/ui/engine.rs`:

```rust
#[tokio::test]
async fn engine_page_needs_sign_in_and_sits_in_the_nav() {
    // GET /ui/engine without cookie → SEE_OTHER; with cookie → 200;
    // nav link a[href="/ui/engine"][aria-current="page"] with text "Engine", after Metrics
}
#[tokio::test]
async fn engine_off_explains_how_to_turn_it_on() {
    // default config: text has "Engine", "off", "AXL_ENGINE_SHADOW=true", "AXL_GITHUB_TOKEN";
    // no "Work queue" heading
}
#[tokio::test]
async fn engine_off_with_stored_rows_shows_them() {
    // record one observation for acme/web; text has "Not running. Showing what it stored
    // before." and "acme/web"; no "Budget" heading
}
#[tokio::test]
async fn engine_on_without_token_says_why() {
    // app_with(|c| c.engine_shadow = true): "on, not running" and "AXL_GITHUB_TOKEN"
}
#[tokio::test]
async fn health_shows_queue_repos_failures_and_budget() {
    // engine_shadow on; app.state.engine.attach(now, "github.com", fake BudgetSource with
    // one credential "env:AXL_GITHUB_TOKEN", graphql share 200 of 1000, spent 37, reserved 1);
    // seed a retrying acme/infra row (missing_permission, message with
    // "<b>pull_requests=read</b>"), an ok truncated acme/api observation, a snapshot.
    // Text has: "Work queue", "retrying", "missing_permission", "acme/api", "truncated",
    // "Failures", "Budget", "env:AXL_GITHUB_TOKEN", "200 (20% of 1000)", "162";
    // the body contains "&lt;b&gt;pull_requests=read" and no "<b>pull_requests"
    // (escaped); every span.chip has non-empty text
}
#[tokio::test]
async fn window_filters_failures_and_rejects_bad_values() {
    // failed observation 2h old: ?window=1h → "No failures in the last hour";
    // ?window=24h → "missing_permission"; ?window=5m → 400
}
#[tokio::test]
async fn health_panel_fragment_renders_without_the_page_shell() {
    // GET /ui/engine/health/panel → 200, contains "Engine", no <nav class="tabs">
}
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test --test ui engine`
Expected: FAIL (404s, missing text).

- [ ] **Step 3: Implement** the handlers (read `settings::effective_or_defaults(..).theme()`
  like `process_metrics.rs`; `pulse: None`), the templates, the nav link, the CSS block and the
  routes.

- [ ] **Step 4: Run**

Run: `cargo test --test ui`
Expected: PASS (the whole UI binary, since the nav changed on every page).

- [ ] **Step 5: Docs.** Add `## Engine` to `docs/web-ui.md` after `## Metrics`: what the Health
  tab shows, that budget and reconcile figures are this server's and reset on restart, that
  the observe log follows `AXL_ENGINE_LOG_RETENTION_DAYS`, the window choices, the off state,
  and that Activity and Shadow arrive with later engine steps. Add Engine to the top-bar tab
  list in "The top bar" if it lists tabs.

- [ ] **Step 6: Commit** `git commit -m "feat: add the Engine page with its Health tab"`

---

### Task 8: Whole-branch verification

- [ ] **Step 1:** `cargo fmt --check`
- [ ] **Step 2:** `cargo clippy --all-targets --features pg-tests -- -D warnings`
- [ ] **Step 3:** `cargo test` (SQLite), then
  `AXL_TEST_PG_URL=postgres://postgres:x@localhost:5432/postgres cargo test --features pg-tests`
  when a local Postgres is available (never a shared or live database).
- [ ] **Step 4:** Look at the page by hand on a throwaway server (`DATABASE_URL=sqlite://<scratch>/axl.db
  AXL_BIND=127.0.0.1:7499 cargo run -- serve`, never the live 7420), engine off and on (with a
  test token or none), light and dark, and at phone width.
- [ ] **Step 5:** Fix anything found, commit with a conventional message.

## Open questions

1. **Show the Engine tab when the engine is off?** Recommendation: **yes, always**, with the
   off state saying how to turn it on. Shadow mode should be visible from day one, and the
   tab costs one word in the top bar. The other option is to show it only when
   `AXL_ENGINE_SHADOW` is set or rows are stored.
2. **Activity and Shadow before DE 3/8: placeholder tabs or nothing?** Recommendation:
   **nothing**. Hide the strip while Health is the only tab. "Comes with DE 3/8" is an
   internal step name that means nothing to a self-hoster, and a dead tab costs a click.
   DE 3/8 adds each tab as one `ENGINE_TABS` line.
3. **Budget counters only in memory?** Recommendation: **yes for DE 1b**. They are this
   process's transport state, and persisting them means a write per request. Revisit in DE
   2/8 (App installation tokens bring their own per-installation budgets) or HS, for example
   by adding the share used to each `engine_observations` row.
4. **One `EngineActivity` outbox row per busy tick?** Recommendation: **yes**. At most one
   per tick, so a few per reconcile, and it keeps the page live through the existing
   `/ui/live` path without a new mechanism. The other option is polling only (`every 30s`),
   with no new event.
