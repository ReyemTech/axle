# Delivery engine, step 1 of 8 (DE 1/8): engine skeleton and shadow reading. Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A forge-neutral delivery engine runs in `axl serve` next to the old poller. Behind
`AXL_ENGINE_SHADOW` it reads every qualifying repo's open PRs with one batched GraphQL query
per repo and writes normalized snapshots to `pr_snapshots`, and nothing else.

**Architecture:** There are four new scoped tables (`engine_work`, `pr_snapshots`, `engine_marks`,
`engine_actions`) behind a new store area, `engine`. Under `src/delivery/engine/` the code is
split into: the neutral model (`model.rs`), the `Forge` trait (observe surface only:
`forge.rs`), the store-backed work queue and its triggers (`queue.rs`), the observer that
turns a claimed work item into snapshots (`observe.rs`), and the shadow loop (`shadow.rs`).
The GitHub adapter (`src/delivery/engine/github/`) has its own small HTTP transport over the
existing `GithubCredentials` seam. It doesn't reuse `GithubClient`, because that client's
`classify` reports a permission 403 as `Secondary` (spec, "Why" item 3) and keeps GraphQL
private. Changing that classification would change the old poller's behaviour, which DE 1/8
must not touch. GitHub types never cross the adapter's boundary.

**Tech Stack:** Rust 2024, tokio, axum (unchanged), reqwest, serde/serde_json, sqlx 0.9
(SQLite and Postgres), `async-trait`, `time`, `sha2`.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md` (§0–§3, §8, §10 and
"Calls made after the builder review"; call 5 sets the shadow budget, call 7 the log, call 9
the names and keys, call 10 the model additions).

## Global Constraints

- Every store method exists in both backends with identical semantics. Recipe (AGENTS.md):
  trait method in `src/store/mod.rs`, shared types in `src/store/engine.rs` (re-exported from
  `store`), bodies in `src/store/{sqlite,postgres}/engine.rs`, a one-line delegate in each
  backend's `mod.rs`, a one-line timed delegate in `src/store/metered.rs`, and a delegate in
  `tests/common/pausing_store.rs` (`self.before("name").await; self.inner.name(..).await`).
- New store behaviour gets a `store_matrix!` test, never a SQLite-only one. Run
  `cargo test --test <file>`; Postgres with `AXL_TEST_PG_URL=… cargo test --features pg-tests`.
- Guarded changes (the claim, finish, snapshot upsert) are one statement whose `WHERE` is the
  rule. Time is computed in Rust (`Clock`) and passed in, never `now()` in SQL.
- Migration file name: `YYYYMMDDHHMM_delivery_engine.sql` stamped with the UTC time you write
  it (this plan uses `202612092000`; re-stamp if a later migration has merged), the same name
  in `migrations/sqlite/` and `migrations/postgres/`.
- Every new table: `scope_id NOT NULL`, the two SQLite triggers (`<table>_scope_required`,
  `<table>_scope_fixed`), and on Postgres `DEFAULT axl_current_scope()`, `ENABLE` + `FORCE ROW
  LEVEL SECURITY`, the `axl_scope` policy, and an index whose first column is `scope_id`.
  Add each table to `store::PURGE_ORDER`. No foreign keys to other tables in this step.
- SQLite statements bind the scope as `?1` and filter every table reference on it;
  `tests/sqlite_scope_lint.rs` must stay green.
- Forge-neutral names only (call 9): tables, columns and types say `forge`, `host`,
  `repo_path`, `number`; never `github_*` outside `src/delivery/engine/github/`.
- PR key everywhere: `(scope, forge, host, repo_path, number)`. In `engine_work`,
  `number = 0` means "the whole repo" (`store::REPO_WORK`); PR and MR numbers start at 1.
- Shadow writes only `engine_work` (its own queue) and `pr_snapshots`. It writes no task,
  event, message, note, mark or action, and sends no GitHub write. `engine_marks` and
  `engine_actions` are created empty; only the log prune touches `engine_actions`.
- `AXL_ENGINE_SHADOW` defaults to off; with it off nothing new runs and no request is sent.
- Shadow cadence: reconcile every 600 s (`AXL_ENGINE_RECONCILE_SECS`, floor 60). Budget cap:
  20 % of the remaining rate budget per credential (`SHADOW_BUDGET_PERCENT = 20`).
  Concurrency: 4 in-flight requests per credential (`SHADOW_CONCURRENCY = 4`).
- `AXL_ENGINE_LOG_RETENTION_DAYS` default 30, `0` keeps forever, pruned once at start and then
  hourly, in batches of 5 000 (`ENGINE_PRUNE_BATCH`), like the wake log.
- Secrets: no token in any error, log line, snapshot or column. `pr_snapshots.credential`
  holds a label (`env:AXL_GITHUB_TOKEN`), never token text.
- Conventional commits; docs (`docs/configuration.md`, `docs/architecture.md`) change in the
  same PR as the feature.
- CI line: `cargo fmt --check` and
  `cargo clippy --all-targets --features pg-tests -- -D warnings`.

## Review Focus

1. **A reconcile must not pull a backed-off item forward.** An item in backoff after a 403 or
   a secondary limit keeps its `not_before` when the 10-minute reconcile enqueues it again;
   only a nudge pulls it forward. Pinned by `enqueue_reconcile_keeps_backoff` (Task 2).
2. **A nudge that lands while the item is leased is not lost.** It sets `requeue`, so
   finishing the lease puts the row back in the queue instead of deleting it. Pinned by
   `enqueue_while_leased_requeues` (Task 2).
3. **Concurrent items can write the same PR out of order.** An older `taken_at` never
   overwrites a newer snapshot. Pinned by `upsert_snapshot_keeps_newer` (Task 3).
4. **A GraphQL `200` that carries `errors`** (including a `FORBIDDEN` on one field, as a
   fine-grained PAT gets) fails the item with a recorded class and message. It writes no
   partial snapshot and drops nothing. Pinned by `graphql_errors_fail_the_observe` and
   `graphql_forbidden_is_missing_permission` (Task 5).
5. **Patch hash cost and correctness.** An unchanged head sends no REST files request and
   keeps the stored hash. A moved head fetches every page. A file without a patch gives
   `patch_hash = None`, not an error. Pinned by `patch_hash_only_when_head_moved` and
   `patch_hash_none_when_a_patch_is_missing` (Task 6).

---

## File map

| File | Responsibility |
|---|---|
| `migrations/{sqlite,postgres}/202612092000_delivery_engine.sql` | The four tables |
| `src/store/engine.rs` | Shared store types: `PrKey`, work and snapshot rows, prune result |
| `src/store/{sqlite,postgres}/engine.rs` | Queue, snapshot and prune SQL |
| `src/delivery/patch.rs` | Neutral patch digest and hash (moved from `review_rounds`) |
| `src/delivery/engine/mod.rs` | Module root, constants, re-exports |
| `src/delivery/engine/model.rs` | `ForgeRepo`, `ChangeRequest`, `Checks`, `Reviews`, `Threads`, `Conversation`, `PrSnapshot` |
| `src/delivery/engine/forge.rs` | `Forge` trait (observe only), `Capabilities`, `ObserveError`, `RepoObservation`, `KnownHead` |
| `src/delivery/engine/queue.rs` | Key conversion, retry policy, reconcile and nudge enqueue |
| `src/delivery/engine/observe.rs` | `Observer`: one claimed work item → snapshots |
| `src/delivery/engine/shadow.rs` | `ShadowEngine`: loop, nudges, prune |
| `src/delivery/engine/github/mod.rs` | `GithubForge` (implements `Forge`), `github_host` |
| `src/delivery/engine/github/transport.rs` | HTTP, credential semaphore, error classes, `ShareBudget` |
| `src/delivery/engine/github/query.rs` | GraphQL text and serde response types |
| `src/delivery/engine/github/map.rs` | GitHub response → neutral model |

---

### Task 1: Migration, the four tables

**Files:**
- Create: `migrations/sqlite/202612092000_delivery_engine.sql`, `migrations/postgres/202612092000_delivery_engine.sql`
- Modify: `src/store/scopes.rs` (`PURGE_ORDER`: length 46 → 50, add the four names in the "no scoped table references these" group), `src/store/archive.rs` (four `TableSpec`s, `Decision::Skipped`), `tests/store_scope.rs:521` (46 → 50), `tests/store_archive.rs:1011` (`LATER` gains the four names)
- Test: `tests/migrations.rs`, `tests/store_scope.rs`, `tests/pg_rls.rs`, `tests/store_archive.rs` (existing catalogue tests)

**Interfaces:**
- Produces the columns (SQLite types; on Postgres `uuid` for ids, `timestamptz` for times,
  `jsonb` for JSON, `boolean`, `bigint`):
  - `engine_work`: `scope_id, id PK, forge, host, repo_path, number INTEGER NOT NULL`
    (0 = repo), `reason CHECK IN ('reconcile','nudge')`, `state CHECK IN
    ('queued','leased') DEFAULT 'queued'`, `not_before, lease_token NULL, lease_until NULL,
    attempts INTEGER DEFAULT 0, requeue INTEGER/boolean DEFAULT 0, last_error NULL,
    last_error_class NULL, created_at, updated_at`. `UNIQUE (scope_id, forge, host,
    repo_path, number)`, plus index `engine_work_claim (scope_id, state, not_before)`.
  - `pr_snapshots`: `scope_id, forge, host, repo_path, number, head_sha, base_sha, state CHECK
    IN ('open','merged','closed'), draft, ci CHECK IN ('passing','pending','failing','none'),
    merge_state CHECK IN ('clean','behind','conflict','blocked','unstable','unknown'),
    patch_hash NULL, snapshot` (JSON; SQLite `CHECK (json_valid(snapshot))`),
    `credential, taken_at`. `PRIMARY KEY (scope_id, forge, host, repo_path, number)`, plus
    index `pr_snapshots_taken (scope_id, taken_at)` for the prune.
  - `engine_marks`: `scope_id, id PK, forge, host, repo_path, number, head_sha, rule, detail`
    (JSON) `, created_at`. `UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)`.
  - `engine_actions`: `scope_id, id PK, forge, host, repo_path, number, head_sha, rule,
    decision CHECK IN ('action','skip'), action_kind NULL, idempotency_key NULL, reason,
    mode CHECK IN ('shadow','live'), outcome CHECK IN ('pending','done','failed','skipped'),
    error_class NULL, detail` (JSON) `, first_seen_at, last_seen_at, seen_count INTEGER
    DEFAULT 1, finished_at NULL`. Indexes `engine_actions_pr (scope_id, forge, host,
    repo_path, number, rule, last_seen_at)` and `engine_actions_seen (scope_id,
    last_seen_at)`. Call 7: one row per (PR, head, rule, decision); DE 3/8 writes it.
- Archive decisions: `engine_work` "the engine's queue; the next reconcile refills it";
  `pr_snapshots` "rebuilt from the forge by the next reconcile"; `engine_actions`
  "operational log, not task history (call 7)"; `engine_marks` "empty until DE 3/8; that
  step decides whether marks move".

- [ ] **Step 1: Update the catalogue tests first** (`PURGE_ORDER`, the count of 50 in
  `store_scope.rs`, the `LATER` list in `store_archive.rs`), then run
  `cargo test --test store_scope --test store_archive --test migrations`.
  Expected: FAIL (count 46 ≠ 50, tables missing).
- [ ] **Step 2: Write both migration files** with the header comment style of
  `202612091559_review_jobs.sql` (each names its twin), `SET LOCAL lock_timeout = '5s';` on
  Postgres, the triggers on SQLite, and RLS plus policy on Postgres.
- [ ] **Step 3: Add the four `TableSpec`s** to `src/store/archive.rs` with the reasons above.
- [ ] **Step 4: Run** `cargo test --test migrations --test store_scope --test store_archive --test sqlite_scope_lint`
  and, with Postgres, `cargo test --features pg-tests --test pg_rls --test store_scope`.
  Expected: PASS (`every_scoped_table_has_scope_index`, `catalogue_rls_forced`,
  `purge_order_matches_catalogue` included).
- [ ] **Step 5: Commit** `feat: delivery engine tables (engine_work, pr_snapshots, engine_marks, engine_actions)`

### Task 2: Store, the engine work queue

**Files:**
- Create: `src/store/engine.rs`, `src/store/sqlite/engine.rs`, `src/store/postgres/engine.rs`, `tests/store_engine.rs`, `tests/store_isolation/engine.rs`
- Modify: `src/store/mod.rs` (`mod engine; pub use engine::*;`, trait methods under a
  `// ---- delivery engine` banner), `src/store/sqlite/mod.rs`, `src/store/postgres/mod.rs`,
  `src/store/metered.rs`, `tests/common/pausing_store.rs`, `tests/store_isolation/main.rs` (`mod engine;`)

**Interfaces:**
- Produces in `src/store/engine.rs`:
  ```rust
  pub const REPO_WORK: i64 = 0;
  #[derive(Debug, Clone, PartialEq, Eq, Hash)]
  pub struct PrKey { pub forge: String, pub host: String, pub repo_path: String, pub number: i64 }
  pub enum WorkReason { Reconcile, Nudge }            // as_str "reconcile" | "nudge", FromStr
  pub enum WorkState { Queued, Leased }               // as_str, FromStr
  pub struct NewEngineWork<'a> { pub key: &'a PrKey, pub reason: WorkReason,
                                 pub not_before: OffsetDateTime, pub now: OffsetDateTime }
  pub struct EngineWork { pub id: Uuid, pub key: PrKey, pub reason: WorkReason,
      pub state: WorkState, pub not_before: OffsetDateTime, pub lease_token: Option<Uuid>,
      pub lease_until: Option<OffsetDateTime>, pub attempts: i64, pub requeue: bool,
      pub last_error: Option<String>, pub last_error_class: Option<String>,
      pub created_at: OffsetDateTime, pub updated_at: OffsetDateTime }
  pub enum WorkEnd<'a> { Done,
      Retry { not_before: OffsetDateTime, error_class: &'a str, error: &'a str } }
  ```
- Trait methods (`Store`):
  ```rust
  /// Dedupes on the key. New key: inserts queued. Existing queued row: a `Nudge` sets
  /// not_before = min(old, new) and reason = nudge; a `Reconcile` changes nothing. Existing
  /// leased row: sets requeue = true (a nudge also lowers not_before). Returns the row.
  async fn enqueue_engine_work(&self, w: &NewEngineWork<'_>) -> StoreResult<EngineWork>;
  /// One guarded UPDATE: leases the row with the smallest not_before that is queued with
  /// not_before <= now, or leased with lease_until < now. New lease_token, lease_until =
  /// now + lease_for. Postgres: subquery `FOR UPDATE SKIP LOCKED`. None when nothing is due.
  async fn claim_engine_work(&self, now: OffsetDateTime, lease_for: Duration)
      -> StoreResult<Option<EngineWork>>;
  /// Only while leased under lease_token. Done and not requeue: deletes the row. Done and
  /// requeue: back to queued, requeue = false, attempts = 0, errors cleared. Retry: queued,
  /// attempts + 1, not_before and the error columns set, requeue = false. false when the
  /// guard fails.
  async fn finish_engine_work(&self, id: Uuid, lease_token: Uuid, end: WorkEnd<'_>,
      now: OffsetDateTime) -> StoreResult<bool>;
  async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>>;
  ```

- [ ] **Step 1: Write the failing `store_matrix!` tests** in `tests/store_engine.rs`:
  ```rust
  store_matrix!(enqueue_dedupes_on_key, |store| async move {
      // two enqueues of the same key → same id, one row; a second key → another id
  });
  store_matrix!(claim_leases_once, |store| async move {
      // one due row: first claim Some (state Leased, lease_until = T0+5m), second claim None
  });
  store_matrix!(claim_skips_not_before, |store| async move {
      // not_before = T0+1m: claim at T0 → None; at T0+1m → Some
  });
  store_matrix!(claim_takes_over_expired_lease, |store| async move {
      // claim at T0 with 5m lease; claim at T0+6m → Some with a new lease_token;
      // finish with the old token → false
  });
  store_matrix!(enqueue_reconcile_keeps_backoff, |store| async move {
      // claim, finish Retry{not_before: T0+15m}; enqueue Reconcile at T0+1m →
      // engine_work(key).not_before == T0+15m; enqueue Nudge → not_before == T0+1m
  });
  store_matrix!(enqueue_while_leased_requeues, |store| async move {
      // claim; enqueue Nudge → requeue true; finish Done → row still present, Queued,
      // requeue false; claim again → Some; finish Done → engine_work(key) is None
  });
  store_matrix!(finish_retry_records_error, |store| async move {
      // Retry{class "missing_permission", error "pull_requests=read"} → attempts 1,
      // last_error_class Some("missing_permission"), state Queued
  });
  ```
  In `tests/store_isolation/engine.rs`, `pg_scope_matrix!(scope_isolation_engine_work, …)`:
  B cannot see (`engine_work`), claim or finish A's row.
- [ ] **Step 2: Run** `cargo test --test store_engine`. Expected: FAIL (methods not defined).
- [ ] **Step 3: Implement** the types in `src/store/engine.rs`, the SQL in both backend files
  (enqueue as `INSERT … ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE`
  with `CASE` on `state` and `excluded.reason`; claim as the review-jobs claim pattern),
  and the delegates in both `mod.rs`, `metered.rs` and `pausing_store.rs`.
- [ ] **Step 4: Run** `cargo test --test store_engine --test sqlite_scope_lint`, then with
  Postgres `cargo test --features pg-tests --test store_engine --test store_isolation`.
  Expected: PASS.
- [ ] **Step 5: Commit** `feat: delivery engine work queue in the store`

### Task 3: Store, PR snapshots and the log prune

**Files:**
- Modify: `src/store/engine.rs`, `src/store/{sqlite,postgres}/engine.rs`, `src/store/mod.rs`, both backend `mod.rs`, `src/store/metered.rs`, `tests/common/pausing_store.rs`, `tests/store_engine.rs`, `tests/store_isolation/engine.rs`

**Interfaces:**
- Consumes: `PrKey` (Task 2).
- Produces:
  ```rust
  pub const ENGINE_PRUNE_BATCH: u32 = 5_000;
  pub struct SnapshotWrite<'a> { pub key: &'a PrKey, pub head_sha: &'a str,
      pub base_sha: &'a str, pub state: &'a str, pub draft: bool, pub ci: &'a str,
      pub merge_state: &'a str, pub patch_hash: Option<&'a str>,
      pub snapshot: &'a serde_json::Value, pub credential: &'a str,
      pub taken_at: OffsetDateTime }
  #[derive(Debug, Clone, PartialEq)]
  pub struct StoredSnapshot { pub key: PrKey, pub head_sha: String, pub base_sha: String,
      pub state: String, pub draft: bool, pub ci: String, pub merge_state: String,
      pub patch_hash: Option<String>, pub snapshot: serde_json::Value,
      pub credential: String, pub taken_at: OffsetDateTime }
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct EnginePruned { pub actions: u64, pub snapshots: u64 }

  /// Upserts the one row per PR, only when s.taken_at >= the stored taken_at
  /// (`ON CONFLICT … DO UPDATE … WHERE`). Whether it wrote.
  async fn upsert_pr_snapshot(&self, s: &SnapshotWrite<'_>) -> StoreResult<bool>;
  async fn pr_snapshot(&self, key: &PrKey) -> StoreResult<Option<StoredSnapshot>>;
  /// Every stored snapshot of one repo, by number.
  async fn repo_pr_snapshots(&self, forge: &str, host: &str, repo_path: &str)
      -> StoreResult<Vec<StoredSnapshot>>;
  /// Deletes up to `batch` engine_actions rows with last_seen_at < before, and up to
  /// `batch` pr_snapshots rows with taken_at < before (a PR still in flight is re-read
  /// every reconcile, so only gone or closed PRs age out).
  async fn prune_engine_log(&self, before: OffsetDateTime, batch: u32)
      -> StoreResult<EnginePruned>;
  ```

- [ ] **Step 1: Write the failing tests** in `tests/store_engine.rs`:
  ```rust
  store_matrix!(upsert_snapshot_round_trips, …);   // write, read back: every field equal,
                                                   // snapshot JSON equal, patch_hash None kept
  store_matrix!(upsert_snapshot_keeps_newer, …);   // write at T0+2m, then T0+1m → false,
                                                   // stored head_sha is the T0+2m one
  store_matrix!(repo_snapshots_by_number, …);      // PRs 7 and 3 of one repo plus one of
                                                   // another repo → [3, 7]
  store_matrix!(prune_engine_log_by_age, …);       // snapshot at T0, another at T0+40d;
                                                   // prune(before T0+30d) → snapshots 1,
                                                   // actions 0; the newer row remains
  ```
  Add `scope_isolation_pr_snapshots`: B reads nothing of A's and its prune deletes 0.
- [ ] **Step 2: Run** `cargo test --test store_engine`. Expected: FAIL.
- [ ] **Step 3: Implement** in both backends plus every delegate (recipe as Task 2). The
  prune on Postgres uses `DELETE … WHERE ctid IN (SELECT ctid … LIMIT $n)`, on SQLite
  `rowid IN (… LIMIT ?2)`, as `prune_wake_attempts` does.
- [ ] **Step 4: Run** `cargo test --test store_engine --test sqlite_scope_lint` and the
  pg-tests line. Expected: PASS.
- [ ] **Step 5: Commit** `feat: pr_snapshots and engine log prune in the store`

### Task 4: The neutral model and the `Forge` trait

**Files:**
- Create: `src/delivery/engine/mod.rs`, `src/delivery/engine/model.rs`, `src/delivery/engine/forge.rs`
- Modify: `src/delivery/mod.rs` (`pub mod engine;`)
- Test: unit tests in `model.rs` and `forge.rs`

**Interfaces:**
- Produces in `model.rs` (all `Debug, Clone, PartialEq, Serialize, Deserialize`; enums
  `#[serde(rename_all = "snake_case")]` with `as_str()` returning the same word):
  ```rust
  pub enum ForgeKind { Github }                       // "github"; FromStr
  pub struct ForgeRepo { pub forge: ForgeKind, pub host: String, pub path: String }
  impl ForgeRepo { pub fn key(&self, number: i64) -> store::PrKey }
  pub enum CrState { Open, Merged, Closed }
  pub enum MergeState { Clean, Behind, Conflict, Blocked, Unstable, Unknown }
  /// How a merged change landed. `Linear` = squash or rebase where the forge can't tell
  /// which (GitHub reads only the merge commit's parent count).
  pub enum MergeMethod { MergeCommit, Squash, Rebase, Linear }
  pub struct Person { pub login: String, pub bot: bool }
  pub struct Commit { pub sha: String, pub authors: Vec<String> }
  pub struct ChangedFile { pub path: String, pub additions: i64, pub deletions: i64,
                           pub change: String }
  pub struct ChangeRequest { pub number: i64, pub state: CrState, pub draft: bool,
      pub title: String, pub author: Option<Person>, pub source_branch: String,
      pub target_branch: String, pub default_branch: Option<String>, pub head_sha: String,
      pub base_sha: String, pub mergeable: Option<bool>, pub merge_state: MergeState,
      pub commits: Vec<Commit>, pub commits_complete: bool, pub files: Vec<ChangedFile>,
      pub files_complete: bool, pub patch_hash: Option<String>,
      pub merge_commit_sha: Option<String>, pub merged_at: Option<OffsetDateTime>,
      pub merge_method: Option<MergeMethod> }
  pub enum CheckRollup { Passing, Pending, Failing, None }
  pub enum CheckState { Pending, Passing, Failing, Neutral, Skipped }
  pub struct Check { pub name: String, pub source: Option<String>, pub state: CheckState,
                     pub required: bool, pub url: Option<String> }
  pub struct Checks { pub rollup: CheckRollup, pub items: Vec<Check>, pub complete: bool }
  pub enum Verdict { Approved, ChangesRequested, Commented }
  pub enum Access { Owner, Member, Collaborator, Contributor, None, Unknown }
  pub struct Review { pub reviewer: Person, pub access: Access, pub verdict: Verdict,
      pub head_sha: Option<String>, pub submitted_at: Option<OffsetDateTime> }
  pub struct Reviews { pub items: Vec<Review> }       // latest verdict per reviewer
  pub const COMMENT_BODY_MAX: usize = 4_000;           // chars kept per comment body
  pub struct Comment { pub id: String, pub author: Option<Person>, pub body: String,
      pub created_at: OffsetDateTime, pub url: Option<String> }
  pub struct Thread { pub resolved: bool, pub outdated: bool, pub path: Option<String>,
                      pub line: Option<i64>, pub first: Option<Comment> }
  pub struct Threads { pub items: Vec<Thread>, pub complete: bool }
  pub struct Conversation { pub comments: Vec<Comment>, pub complete: bool }
  pub struct PrSnapshot { pub repo: ForgeRepo, pub change: ChangeRequest,
      pub checks: Checks, pub reviews: Reviews, pub threads: Threads,
      pub conversation: Conversation, pub taken_at: OffsetDateTime,
      pub observed_with: String }
  impl PrSnapshot {
      pub fn key(&self) -> store::PrKey;
      /// The JSON for `pr_snapshots.snapshot`.
      pub fn to_json(&self) -> serde_json::Value;
      pub fn from_stored(s: &store::StoredSnapshot) -> Result<Self, serde_json::Error>;
  }
  ```
  Findings parsed from threads (P-badges) belong to the `ReviewService` seam and come in
  DE 3/8. `Releases` and `Deployments` come in DE 4/8.
- Produces in `forge.rs`:
  ```rust
  pub struct KnownHead { pub head_sha: String, pub patch_hash: Option<String> }
  pub type KnownHeads = std::collections::HashMap<i64, KnownHead>;
  pub struct RepoObservation { pub snapshots: Vec<PrSnapshot>, pub truncated: bool }
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct Capabilities { pub batch_observe: bool, pub required_checks: bool,
      pub review_threads: bool, pub exact_merge_method: bool }
  #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
  pub enum ObserveError {
      NoCredential, InvalidCredential,
      MissingPermission { permission: Option<String> },
      NotFound,
      RateLimited { until: OffsetDateTime },
      SecondaryLimit { until: OffsetDateTime },
      BudgetCapped { until: OffsetDateTime },
      Query { messages: Vec<String> },
      Transient(String),
      Decode,
  }
  impl ObserveError {
      /// "no_credential" | "invalid_credential" | "missing_permission" | "not_found" |
      /// "rate_limited" | "secondary_limit" | "budget_capped" | "query" | "transient" | "decode"
      pub fn class(&self) -> &'static str;
      /// The forge-given time to try again, for the three limit classes.
      pub fn until(&self) -> Option<OffsetDateTime>;
  }
  #[async_trait]
  pub trait Forge: Send + Sync {
      fn kind(&self) -> ForgeKind;
      /// The host this adapter's ForgeRepos carry (github.com, a GHES host).
      fn host(&self) -> &str;
      fn capabilities(&self) -> Capabilities;
      /// Open change requests of `repo`, batched and paged. `known` lets the adapter skip
      /// the patch fetch for an unchanged head.
      async fn observe_repo(&self, repo: &ForgeRepo, known: &KnownHeads)
          -> Result<RepoObservation, ObserveError>;
      /// One change request in any state; None when the forge shows none.
      async fn observe_one(&self, repo: &ForgeRepo, number: i64, known: Option<&KnownHead>)
          -> Result<Option<PrSnapshot>, ObserveError>;
  }
  ```
  The trait's doc comment states: `perform` and `contains` are declared in DE 3/8,
  `releases` and `deployments` in DE 4/8, `parse_webhook` in DE 5/8.

- [ ] **Step 1: Write the failing unit tests:**
  ```rust
  #[test] fn snapshot_json_round_trip()      // a full PrSnapshot → to_json → from JSON == original
  #[test] fn enum_words_are_neutral()        // MergeState::Unstable.as_str() == "unstable",
                                             // CheckRollup::None == "none", CrState::Merged == "merged";
                                             // serde_json::to_value matches as_str for every variant
  #[test] fn repo_key_uses_neutral_names()   // ForgeRepo{github, "github.com", "acme/web"}.key(7)
                                             // == PrKey{"github","github.com","acme/web",7}
  #[test] fn observe_error_classes()         // every variant's class() is the word above;
                                             // until() Some only for the three limit classes;
                                             // Display of MissingPermission{Some("pull_requests=read")}
                                             // contains "pull_requests=read"
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::engine`. Expected: FAIL (module missing).
- [ ] **Step 3: Implement** the types and the trait; `mod.rs` declares `model`, `forge`
  (and, empty for now, nothing else) and re-exports `ForgeRepo`, `PrSnapshot`, `Forge`,
  `ObserveError`.
- [ ] **Step 4: Run** `cargo test --lib delivery::engine`. Expected: PASS.
- [ ] **Step 5: Commit** `feat: neutral change-request model and Forge observe trait`

### Task 5: GitHub adapter transport (credentials, concurrency, error classes, budget)

**Files:**
- Create: `src/delivery/engine/github/mod.rs` (skeleton: `GithubForge` struct, `new`, `github_host`), `src/delivery/engine/github/transport.rs`
- Modify: `src/delivery/engine/mod.rs` (`pub mod github;`)
- Test: unit tests in `transport.rs`; `tests/engine_github.rs` (against `tests/common/github_stub.rs`)

**Interfaces:**
- Consumes: `GithubCredentials`, `TokenPurpose::Read`, `SecretToken` (`src/delivery/github/credentials.rs`), `RepoRef` (`src/delivery/links.rs`), `graphql_url` (`src/delivery/github/client.rs`), `ObserveError` (Task 4).
- Produces:
  ```rust
  // github/mod.rs
  pub struct GithubForgeOptions { pub concurrency: usize, pub budget_percent: Option<u8>,
                                  pub credential_label: String }
  pub struct GithubForge { /* transport, host, label */ }
  impl GithubForge {
      pub fn new(api_url: String, read: Arc<dyn GithubCredentials>, clock: Arc<dyn Clock>,
                 opts: GithubForgeOptions) -> Self;
  }
  /// "github.com" for https://api.github.com; the host for a GHES base ending in /api/v3;
  /// the URL's host otherwise (the tests' loopback stub keeps its port).
  pub fn github_host(api_url: &str) -> String;

  // github/transport.rs (pub(crate))
  pub(crate) struct Transport { /* reqwest::Client, api_url, creds, Semaphore(concurrency),
                                   Mutex<CredState>, clock */ }
  pub(crate) struct GqlEnvelope<T> { pub data: Option<T>, pub errors: Vec<GqlError> }
  pub(crate) struct GqlError { pub message: String, pub kind: Option<String>,
                               pub path: Vec<serde_json::Value> }   // "type" → kind
  impl Transport {
      /// One POST to graphql_url with the Read token, holding one permit. Non-2xx →
      /// classify. A 2xx with errors → classify_graphql (no data returned). Reads
      /// rateLimit { cost remaining resetAt } from the data into the GraphQL ShareBudget.
      pub async fn graphql<T: DeserializeOwned>(&self, repo: &RepoRef, query: &str,
          vars: serde_json::Value) -> Result<T, ObserveError>;
      /// One REST GET, holding one permit; reads x-ratelimit-* into the REST ShareBudget;
      /// returns the body and the Link header's next page.
      pub async fn rest_get<T: DeserializeOwned>(&self, repo: &RepoRef, path_and_query: &str)
          -> Result<(T, Option<u32>), ObserveError>;
  }
  /// 401 → InvalidCredential. 404 → NotFound. 403/429: x-ratelimit-remaining "0" →
  /// RateLimited{reset}; retry-after → SecondaryLimit{now + secs}; body mentions
  /// "secondary rate limit" → SecondaryLimit{now + 60 s}; otherwise MissingPermission with
  /// x-accepted-github-permissions (None when absent). 5xx → Transient.
  pub(crate) fn classify(status: u16, headers: &HeaderMap, body: &[u8], now: OffsetDateTime)
      -> ObserveError;
  /// Any error of type FORBIDDEN → MissingPermission{ Some("graphql: <path>") }; type
  /// RATE_LIMITED → RateLimited{now + 60 s}; else Query{messages}.
  pub(crate) fn classify_graphql(errors: &[GqlError], now: OffsetDateTime) -> ObserveError;
  /// The engine's share of one budget window. Window = one reset time.
  pub(crate) struct ShareBudget { percent: u8, reset: Option<OffsetDateTime>,
                                  start_remaining: Option<u32>, spent: u32 }
  impl ShareBudget {
      pub fn new(percent: u8) -> Self;
      /// A new reset time starts a new window: start_remaining = remaining, spent = 0.
      pub fn observe(&mut self, remaining: u32, reset: OffsetDateTime);
      pub fn spend(&mut self, cost: u32);
      /// Ok while spent < start_remaining * percent / 100, or nothing is known yet, or the
      /// window's reset has passed; Err(reset) when the share is used up.
      pub fn allows(&self, now: OffsetDateTime) -> Result<(), OffsetDateTime>;
  }
  ```
  `CredState` also holds `backoff_until: Option<OffsetDateTime>`. A `SecondaryLimit` or
  `RateLimited` result sets it, and while it lies in the future every call returns
  `SecondaryLimit { until }` / `RateLimited { until }` without sending: that's the backoff on
  this credential. A missing token is `NoCredential`. A permit is held for the whole request.
  DE 1/8 has one read credential per scope, so one `Transport` is one credential; DE 2/8 keys
  a map of these by resolved credential.

- [ ] **Step 1: Write the failing tests.** Unit tests in `transport.rs`:
  ```rust
  #[test] fn classify_permission_403()        // 403 + x-accepted-github-permissions:
                                              // "pull_requests=read" → MissingPermission{Some("pull_requests=read")}
  #[test] fn classify_secondary_403()         // 403 + retry-after: 30 → SecondaryLimit{T0+30s};
                                              // 403 + body "You have exceeded a secondary rate limit"
                                              // → SecondaryLimit{T0+60s}
  #[test] fn classify_exhausted_and_401()     // 403 + remaining 0 + reset → RateLimited{reset};
                                              // 401 → InvalidCredential; 502 → Transient
  #[test] fn share_budget_caps_at_percent()   // observe(1000, R); spend 199 → allows Ok;
                                              // spend 1 → Err(R); at R+1s → Ok; observe(500, R2)
                                              // → new window, Ok until 100 spent
  #[test] fn github_host_from_api_url()       // api.github.com → "github.com";
                                              // https://ghe.acme.io/api/v3 → "ghe.acme.io"
  ```
  Stub tests in `tests/engine_github.rs`:
  ```rust
  #[tokio::test] async fn graphql_errors_fail_the_observe()
      // stub POST /graphql 200 {"data":{…},"errors":[{"message":"boom"}]} →
      // Err(Query{messages == ["boom"]})
  #[tokio::test] async fn graphql_forbidden_is_missing_permission()
      // errors [{"type":"FORBIDDEN","path":["repository","pullRequests"]}] →
      // MissingPermission{Some(p)} with p containing "repository.pullRequests"
  #[tokio::test] async fn secondary_limit_backs_off_the_credential()
      // first POST 403 retry-after 120 → SecondaryLimit; a second call (another repo)
      // sends no request (stub.requests().len() == 1) and returns SecondaryLimit{same until}
  #[tokio::test] async fn concurrency_is_bounded()
      // concurrency 2, stub delays responses; 5 parallel calls → stub never sees more
      // than 2 in flight (stub records a max-in-flight counter; add `delay(ms)` to
      // StubResponse if missing)
  #[tokio::test] async fn no_token_sends_nothing()
      // StaticToken(None) → Err(NoCredential), stub saw 0 requests
  #[tokio::test] async fn token_never_in_error_text()
      // token "ghp_SECRETX"; every error's Display and Debug lacks "SECRETX"
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::engine::github` and
  `cargo test --test engine_github`. Expected: FAIL.
- [ ] **Step 3: Implement** `transport.rs` and the `GithubForge::new` / `github_host`
  skeleton. Headers: `Accept: application/vnd.github+json`, `User-Agent: axle`,
  `X-GitHub-Api-Version: 2022-11-28` on REST. No redirects; reuse the 30 s request timeout
  the client uses. Extend `GithubStub` only as the concurrency test needs (delay plus a
  max-in-flight counter).
- [ ] **Step 4: Run** the two commands again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: GitHub engine transport with error classes and budget share`

### Task 6: GitHub adapter observe (batched query, mapping, patch hash)

**Files:**
- Create: `src/delivery/patch.rs`, `src/delivery/engine/github/query.rs`, `src/delivery/engine/github/map.rs`
- Modify: `src/delivery/mod.rs` (`pub mod patch;`), `src/service/delivery/review_rounds.rs:120-166` (`file_digest` delegates to `patch::file_digest`; `pub use crate::delivery::patch::patch_hash;`; `hex` moves), `src/delivery/engine/github/mod.rs` (`impl Forge for GithubForge`)
- Test: unit tests in `patch.rs` and `map.rs`; `tests/engine_github.rs`

**Interfaces:**
- Consumes: `Transport::graphql`, `Transport::rest_get` (Task 5); `api::PrFile` (`src/delivery/github/api.rs`, stays inside the adapter); model and trait (Task 4).
- Produces:
  ```rust
  // src/delivery/patch.rs (byte-identical hashes to today's review_rounds)
  pub struct FilePatch<'a> { pub filename: &'a str, pub previous_filename: Option<&'a str>,
                             pub status: Option<&'a str>, pub patch: Option<&'a str> }
  pub fn file_digest(f: &FilePatch<'_>) -> String;
  pub fn patch_hash(digests: &[String]) -> Option<String>;

  // github/query.rs
  pub(crate) const PR_PAGE: u32 = 20;          // PRs per GraphQL page
  pub(crate) const MAX_PAGES: u32 = 5;         // 100 open PRs per repo per reconcile
  pub(crate) const OPEN_PRS_QUERY: &str;       // repository.pullRequests(states: OPEN, first, after,
                                               //   orderBy: {field: CREATED_AT, direction: DESC})
  // A pass that stops at MAX_PAGES keeps its endCursor in memory, per repo; the next pass
  // resumes from it, and a pass that reaches the last page clears it, so every open PR is
  // read across a few passes. A cursor GitHub rejects is dropped and the pass restarts at the
  // top. Creation order, not update order: activity reorders PRs by update time, so a kept
  // cursor would skip PRs that move across it between passes. Capped passes still report
  // `truncated`.
  pub(crate) const ONE_PR_QUERY: &str;         // repository.pullRequest(number)
  // both share one `fragment Cr on PullRequest` and select rateLimit { cost remaining resetAt }
  pub(crate) struct GqlPr { … }                // serde mirror of the fragment

  // github/map.rs
  pub(crate) fn to_snapshot(repo: &ForgeRepo, pr: &GqlPr, default_branch: Option<&str>,
      patch_hash: Option<String>, taken_at: OffsetDateTime, label: &str) -> PrSnapshot;
  pub(crate) fn merge_state(word: &str) -> MergeState;
  pub(crate) fn check_state(status: Option<&str>, conclusion_or_state: Option<&str>) -> CheckState;
  pub(crate) fn rollup(word: Option<&str>) -> CheckRollup;
  ```
- The `Cr` fragment's fields:
  - `number, title, state, isDraft, url, createdAt, updatedAt`
  - `author { __typename login }`
  - `headRefName, headRefOid, baseRefName, baseRefOid`
  - `mergeable, mergeStateStatus, mergedAt, mergeCommit { oid parents { totalCount } }`
  - `commits(last: 30) { totalCount nodes { commit { oid authors(first: 3) { nodes { user { login } email } } } } }`
  - `latestHeadCheck: commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 100) { pageInfo { hasNextPage } nodes { __typename ... on CheckRun { name status conclusion detailsUrl checkSuite { app { slug } } } ... on StatusContext { context state targetUrl } } } } } }`, plus `baseRef { branchProtectionRule { requiredStatusCheckContexts requiredStatusChecks { context } } }`. `Check.required` comes from the base branch's protection rule, not from `isRequired`: its `pullRequestId`/`pullRequestNumber` argument must be a literal or a request variable, so a batched repo query cannot give each PR its own value. Rulesets come in a later step.
  - `latestReviews(first: 50) { nodes { author { __typename login } authorAssociation state submittedAt commit { oid } } }`
  - `reviewThreads(first: 50) { totalCount nodes { isResolved isOutdated path line comments(first: 1) { nodes { id author { __typename login } body createdAt url } } } }`
  - `comments(last: 50) { totalCount nodes { id author { __typename login } body createdAt url } }`
  - `files(first: 100) { totalCount nodes { path additions deletions changeType } }`
  - repository level: `defaultBranchRef { name }`
- Mappings (pinned by tests):
  - `mergeStateStatus`: CLEAN, HAS_HOOKS → `Clean`; BEHIND → `Behind`; DIRTY → `Conflict`;
    BLOCKED, DRAFT → `Blocked`; UNSTABLE → `Unstable`; UNKNOWN or anything else → `Unknown`.
  - `mergeable`: MERGEABLE → `Some(true)`, CONFLICTING → `Some(false)`, else `None`.
  - Check runs: not COMPLETED → `Pending`. SUCCESS → `Passing`. NEUTRAL → `Neutral`.
    SKIPPED → `Skipped`. FAILURE, TIMED_OUT, CANCELLED, ACTION_REQUIRED, STARTUP_FAILURE and
    STALE → `Failing`.
  - Status contexts: SUCCESS → `Passing`; PENDING, EXPECTED → `Pending`; FAILURE, ERROR →
    `Failing`.
  - Rollup: SUCCESS → `Passing`; PENDING, EXPECTED → `Pending`; FAILURE, ERROR → `Failing`;
    no rollup → `None`.
  - Merge method: 2+ parents → `MergeCommit`, 1 parent → `Linear`, not merged → `None`.
    `capabilities().exact_merge_method = false`.
  - Reviews: APPROVED, CHANGES_REQUESTED and COMMENTED map; PENDING and DISMISSED are
    dropped. `Bot` typename → `bot: true`. `authorAssociation` OWNER, MEMBER, COLLABORATOR
    and CONTRIBUTOR map to the `Access` of the same name; NONE, FIRST_TIMER and
    FIRST_TIME_CONTRIBUTOR → `None`; anything else → `Unknown`.
  - A `*_complete` flag is false when `totalCount` exceeds the nodes returned or
    `hasNextPage` is true. Comment bodies are cut to `COMMENT_BODY_MAX` characters.
- Patch hash: for an open PR whose `known` entry is missing or names another head, the
  adapter reads `GET /repos/{o}/{r}/pulls/{n}/files?per_page=100&page=N` (up to 30 pages)
  and computes `patch_hash` from the `file_digest` of each file. Otherwise it carries
  `known.patch_hash`. A merged or closed PR also carries `known.patch_hash`.
- `observe_repo` pages until `hasNextPage` is false or `MAX_PAGES`; it sets `truncated` when
  the page cap is reached. `observe_one` returns `Ok(None)` when `pullRequest` is null.

- [ ] **Step 1: Write the failing tests.**
  ```rust
  // patch.rs
  #[test] fn patch_digest_matches_review_rounds()  // same PrFile through review_rounds::file_digest
                                                   // and patch::file_digest → equal; fixture hash
                                                   // equals the literal hex today's code produces
  // map.rs
  #[test] fn merge_state_words()                   // every row of the table above
  #[test] fn check_states_and_rollup()             // CheckRun TIMED_OUT → Failing, IN_PROGRESS → Pending,
                                                   // StatusContext EXPECTED → Pending; required flag copied
  #[test] fn merge_method_from_parent_count()      // 2 → MergeCommit, 1 → Linear
  #[test] fn truncated_lists_are_marked()          // threads totalCount 51 with 50 nodes → complete false
  #[test] fn long_comment_is_cut()                 // 5 000-char body → 4 000 chars
  ```
  ```rust
  // tests/engine_github.rs
  #[tokio::test] async fn observe_repo_pages_and_maps()
      // two GraphQL pages (hasNextPage then not) of 1 PR each → 2 snapshots, repo.host
      // "127.0.0.1:<port>", observed_with == label, truncated false, exactly 2 POSTs plus
      // 2 files GETs (no known heads)
  #[tokio::test] async fn observe_repo_stops_at_page_cap()
      // every page has next → 5 POSTs, truncated true
  #[tokio::test] async fn patch_hash_only_when_head_moved()
      // known {7: head "aaa", hash Some("h")}, GraphQL head "aaa" → no files GET, hash Some("h");
      // GraphQL head "bbb" → files GET pages 1 and 2 (Link next), hash = patch_hash(digests)
  #[tokio::test] async fn patch_hash_none_when_a_patch_is_missing()
      // one file without "patch" → snapshot.change.patch_hash None, Ok
  #[tokio::test] async fn observe_one_absent_pr_is_none()
      // {"data":{"repository":{"pullRequest":null}}} → Ok(None)
  #[tokio::test] async fn observe_merged_pr()
      // state MERGED, mergedAt, mergeCommit parents 2 → CrState::Merged, merge_method MergeCommit,
      // no files GET
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::patch delivery::engine::github` and
  `cargo test --test engine_github`. Expected: FAIL.
- [ ] **Step 3: Implement** `patch.rs` (move the bodies, leave the `review_rounds` wrappers),
  then `query.rs`, `map.rs`, and `impl Forge for GithubForge` (`kind` Github, `host` from
  `github_host`, `capabilities` `{batch_observe: true, required_checks: true,
  review_threads: true, exact_merge_method: false}`). `ForgeRepo.path` → `RepoRef` via
  `RepoRef::parse`; a path that doesn't parse → `NotFound`.
- [ ] **Step 4: Run** the commands again, plus `cargo test --test github_poller` (the
  `review_rounds` wrappers must not change hashes). Expected: PASS.
- [ ] **Step 5: Commit** `feat: GitHub engine adapter observes PRs in one batched query`

### Task 7: Work queue triggers and the observer

**Files:**
- Create: `src/delivery/engine/queue.rs`, `src/delivery/engine/observe.rs`
- Modify: `src/delivery/engine/mod.rs`
- Test: unit tests in `queue.rs`; `tests/engine_observe.rs` (a `FakeForge` implementing `Forge`, scripted per repo)

**Interfaces:**
- Consumes: the store methods from Tasks 2 and 3, `store::delivery_in_flight`, `store::list_project_delivery`, `Forge` and the model (Task 4).
- Produces:
  ```rust
  // queue.rs
  pub const WORK_LEASE: time::Duration = time::Duration::minutes(5);
  /// Retry policy. The limit classes → their until. MissingPermission, InvalidCredential,
  /// NotFound, NoCredential → now + max(reconcile, 15 min). Transient, Query, Decode →
  /// now + min(60 s * 2^attempts, 30 min).
  pub fn retry_at(err: &ObserveError, attempts: i64, now: OffsetDateTime,
                  reconcile: time::Duration) -> OffsetDateTime;
  /// The work item's repo and PR (None for REPO_WORK); None when its forge word is
  /// unknown.
  pub fn work_target(work: &EngineWork) -> Option<(ForgeRepo, Option<i64>)>;
  /// The repos to read: projects with enabled stages, github_enabled and a repo that
  /// parses (the old poller's filter), as ForgeRepo { Github, host, "owner/name" },
  /// deduped.
  pub async fn qualifying_repos(store: &dyn Store, host: &str) -> StoreResult<Vec<ForgeRepo>>;
  /// One Reconcile repo item per qualifying repo, not_before = now. How many.
  pub async fn enqueue_reconcile(store: &dyn Store, host: &str, now: OffsetDateTime)
      -> StoreResult<usize>;
  /// One Nudge repo item, not_before = now.
  pub async fn enqueue_nudge(store: &dyn Store, repo: &ForgeRepo, now: OffsetDateTime)
      -> StoreResult<EngineWork>;

  // observe.rs
  #[derive(Debug, thiserror::Error)]
  pub enum ItemError { #[error(transparent)] Observe(ObserveError),
                       #[error(transparent)] Store(StoreError) }
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct ItemReport { pub written: usize, pub observed_one: usize, pub truncated: bool }
  pub struct Observer { store: Arc<dyn Store>, clock: Arc<dyn Clock>, forge: Arc<dyn Forge>,
                        log: LogSink }
  impl Observer {
      pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, forge: Arc<dyn Forge>,
                 log: LogSink) -> Self;
      /// Repo item: known heads from repo_pr_snapshots → observe_repo → upsert each snapshot.
      /// Then observe_one each in-flight linked PR of this repo (delivery_in_flight, same
      /// owner/name) missing from the open set whose stored state is not already merged or
      /// closed, and upsert it. PR item: observe_one → upsert. Writes nothing on Err.
      /// Known limit (follow-up axl-214ee6b2): a pass is all-or-nothing, so one PR whose read
      /// keeps failing, or a first observe that needs more REST requests than one budget
      /// window allows (many PRs with many file pages), repeats without progress. The
      /// follow-up persists each PR's snapshot as it completes, so later windows resume.
      pub async fn run(&self, work: &EngineWork) -> Result<ItemReport, ItemError>;
      /// Claims due items one at a time and runs them with up to `parallel` in flight. Each
      /// ends Done, or Retry at retry_at(…) with the error's class() and Display. A
      /// StoreError is a Retry of class "store". Stops when nothing is due. Returns
      /// (finished, failed).
      pub async fn drain(&self, parallel: usize, reconcile: time::Duration) -> (usize, usize);
  }
  ```
  Each failure is logged through a `LogSink` (`delivery::github::poller::stderr_log` style)
  as `engine: observe <host>/<path>: <class>: <message>` (`LogSink` is
  `delivery::github::poller::LogSink`).

- [ ] **Step 1: Write the failing tests.**
  ```rust
  // queue.rs
  #[test] fn retry_at_by_class()       // SecondaryLimit{U} → U; MissingPermission at reconcile
                                       // 10 min → now+15m; Transient attempts 0 → now+60s,
                                       // attempts 10 → now+30m
  // tests/engine_observe.rs (store_matrix! so both backends run)
  store_matrix!(reconcile_enqueues_qualifying_repos, …)
      // projects: A (stages, github, acme/web), B (stages, github, acme/web), C (no stages,
      // acme/api), D (stages, github off, acme/cli) → enqueue_reconcile == 1; one item,
      // key acme/web number 0, reason Reconcile; a second call → still 1 row
  store_matrix!(observer_writes_open_snapshots, …)
      // FakeForge returns PRs 1 and 2 → repo item Done, pr_snapshot for both, state "open"
  store_matrix!(observer_passes_known_heads, …)
      // stored snapshot of PR 1 at head "aaa" hash "h" → FakeForge receives known {1: aaa/h}
  store_matrix!(observer_reads_linked_closed_pr, …)
      // an in-flight task links PR 9, not in the open set → observe_one(9) called once,
      // snapshot state "merged"; a second run with PR 9 stored merged → not called again
  store_matrix!(permission_error_stops_only_that_repo, …)
      // repo A → MissingPermission, repo B → Ok; drain → B's snapshots written, A's work row
      // Queued, last_error_class "missing_permission", not_before = now+15m
  store_matrix!(observer_writes_nothing_on_error, …)
      // FakeForge Query{["boom"]} → no pr_snapshots rows, last_error "…boom…"
  store_matrix!(observer_never_writes_task_state, …)
      // after a drain: task events, messages and engine_actions/engine_marks counts unchanged
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::engine::queue` and
  `cargo test --test engine_observe`. Expected: FAIL.
- [ ] **Step 3: Implement** `queue.rs` and `observe.rs` (`drain` uses
  `futures::stream::iter(..).buffer_unordered(parallel)` over claimed items, or a `JoinSet`).
- [ ] **Step 4: Run** the commands again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: engine work queue triggers and observer`

### Task 8: Shadow engine, config, nudge, prune, server wiring and docs

**Files:**
- Create: `src/delivery/engine/shadow.rs`, `tests/engine_shadow.rs`
- Modify: `src/config.rs` (three fields, parsing, `ConfigError::EngineReconcileSecs(String)`, tests), `src/delivery/github/poller.rs` (`HandleInner` and `PollerHandle`: engine nudges), `src/main.rs` (`start_engine_shadow(&state)` after `start_github_poller`), `src/delivery/engine/mod.rs`, `docs/configuration.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `Observer`, `enqueue_reconcile`, `enqueue_nudge` (Task 7); `GithubForge` (Tasks 5 and 6); `prune_engine_log`, `ENGINE_PRUNE_BATCH` (Task 3); `AppState.github`, `AppState.poller`, `Shutdown`.
- Produces:
  ```rust
  // src/config.rs, on ServerConfig
  /// AXL_ENGINE_SHADOW (default false): run the delivery engine in shadow (reads only).
  pub engine_shadow: bool,
  /// AXL_ENGINE_RECONCILE_SECS (default 600, at least 60).
  pub engine_reconcile: std::time::Duration,
  /// AXL_ENGINE_LOG_RETENTION_DAYS (default 30; 0 keeps forever).
  pub engine_log_retention_days: u32,

  // poller.rs, PollerHandle (old nudge() also records an engine nudge while listening)
  pub fn listen_engine(&self);                       // sets an AtomicBool
  pub fn take_engine_nudges(&self) -> Vec<RepoRef>;  // drains a HashSet<String>
  pub async fn engine_nudged(&self);                 // a second Notify

  // shadow.rs
  pub const SHADOW_BUDGET_PERCENT: u8 = 20;
  pub const SHADOW_CONCURRENCY: usize = 4;
  pub const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct ShadowReport { pub enqueued: usize, pub finished: usize, pub failed: usize }
  pub struct ShadowEngine { /* store, clock, observer, host, reconcile, retention, handle */ }
  impl ShadowEngine {
      /// None unless config.engine_shadow and state.github are both set. Builds
      /// GithubForge over state.github.read with { SHADOW_CONCURRENCY,
      /// Some(SHADOW_BUDGET_PERCENT), "env:AXL_GITHUB_TOKEN" } and calls
      /// handle.listen_engine().
      pub fn from_state(state: &AppState) -> Option<Self>;
      /// Enqueues a reconcile when `reconcile`, enqueues each pending nudge, then drains.
      pub async fn tick_once(&self, reconcile: bool) -> ShadowReport;
      /// prune_engine_log(now - retention, ENGINE_PRUNE_BATCH) until a batch comes back short;
      /// nothing with retention 0.
      pub async fn prune_once(&self) -> StoreResult<EnginePruned>;
      /// tick_once(true) at start and every engine_reconcile; tick_once(false) on a nudge;
      /// prune at start and every PRUNE_EVERY in its own task; each tick runs in a spawned task
      /// so a panic is logged and the loop goes on (as Poller::run does). Ends on shutdown.
      pub async fn run(self: Arc<Self>, shutdown: Shutdown);
  }
  ```
- `main.rs` prints `axl: delivery engine: shadow on (reads only, reconcile every {n}s)`, or
  `axl: delivery engine: off` (no flag) / `off (AXL_ENGINE_SHADOW set but no AXL_GITHUB_TOKEN)`.

- [ ] **Step 1: Write the failing tests.**
  ```rust
  // src/config.rs
  #[test] fn engine_config_defaults()          // shadow false, reconcile 600 s, retention 30
  #[test] fn engine_config_parses()            // AXL_ENGINE_SHADOW=true, RECONCILE_SECS=120,
                                               // RETENTION_DAYS=0 → as given; RECONCILE_SECS=59
                                               // → Err(EngineReconcileSecs); SHADOW=yes → BadBool
  // tests/engine_shadow.rs (GithubStub + sqlite store + a project with stages and an
  // in-flight task linking PR 7 of acme/web)
  #[tokio::test] async fn shadow_off_by_default()
      // default config → ShadowEngine::from_state is None
  #[tokio::test] async fn shadow_tick_writes_only_snapshots()
      // tick_once(true) → pr_snapshot(acme/web#7) Some; stub saw only POST /graphql and
      // GET …/pulls/7/files; task events, messages, engine_actions, engine_marks unchanged;
      // engine_work row gone (Done)
  #[tokio::test] async fn nudge_enqueues_without_reconcile()
      // state.poller.nudge(acme/web); tick_once(false) → one GraphQL POST; without a nudge,
      // tick_once(false) → none
  #[tokio::test] async fn shadow_respects_budget_share()
      // GraphQL rateLimit remaining 10, cost 1 per page; three repos → the third item
      // ends Retry with class "budget_capped" and not_before == resetAt
  #[tokio::test] async fn prune_once_uses_retention()
      // snapshot taken 40 days before the clock → prune_once removes it; retention 0 → 0
  ```
- [ ] **Step 2: Run** `cargo test --lib config` and `cargo test --test engine_shadow`.
  Expected: FAIL.
- [ ] **Step 3: Implement** the config fields (`boolean`, `non_negative` and a floor check
  as `AXL_GITHUB_POLL_SECS` does), the `PollerHandle` additions, `shadow.rs` and
  `start_engine_shadow` in `main.rs`.
- [ ] **Step 4: Write the docs.**
  - `docs/configuration.md`: rows for `AXL_ENGINE_SHADOW` (default `false`; reads only,
    uses the `AXL_GITHUB_TOKEN` read credential, at most 20 % of its remaining budget,
    writes only `pr_snapshots`), `AXL_ENGINE_RECONCILE_SECS` (`600`, at least `60`) and
    `AXL_ENGINE_LOG_RETENTION_DAYS` (`30`, swept hourly, `0` keeps forever), next to the
    `AXL_GITHUB_*` rows.
  - `docs/architecture.md`: a short "Delivery engine (shadow)" section (trigger → queue →
    observer → snapshots; forge-neutral model; GitHub adapter boundary; shadow writes only
    snapshots; the spec link). Add a `src/delivery/engine/` row and an `engine` store-area
    row to the components table, and `engine` to the areas list in "Stores".
- [ ] **Step 5: Run** `cargo test --lib config`, `cargo test --test engine_shadow`, then the
  full gate: `cargo fmt --check`,
  `cargo clippy --all-targets --features pg-tests -- -D warnings`, `cargo test`, and the
  pg-tests line. Expected: PASS.
- [ ] **Step 6: Commit** `feat: delivery engine shadow mode behind AXL_ENGINE_SHADOW`

---

## Spec decisions this plan makes (for the reviewer)

- **"Writes only `pr_snapshots`"** is read as: no task, message, note, mark, action or forge
  write. The engine's own queue (`engine_work`) is written, because enqueue and claim need it.
  Observe failures are recorded on the work row (`last_error`, `last_error_class`,
  `attempts`) and logged. `engine_actions` stays empty until DE 3/8.
- **Repo-level work** uses `number = 0` in the PR key, not a nullable column, so one unique
  index dedupes repo and PR items on both backends.
- **Which PRs get snapshots:** every open PR of a qualifying repo (the link rule in DE 3/8
  needs unlinked PRs), plus linked in-flight PRs that are no longer open, read once each
  through `observe_one` until a merged or closed snapshot is stored. Snapshots age out by
  `taken_at` under the log retention.
- **The 20 % cap** applies to each budget the adapter spends separately (GraphQL points via
  `rateLimit`, REST via `x-ratelimit-*`), per window, against the remaining count at the
  window's start. It lives in the adapter as `BudgetCapped`, so the trait keeps exactly
  `observe_repo`, `observe_one` and `capabilities` (plus `kind` and `host`).
- **Merge method:** GitHub's parent count can't tell squash from rebase, so the model has a
  fourth value, `Linear`, and `capabilities().exact_merge_method = false`.
- **GraphQL errors** fail the whole observe (no partial snapshot). A field-level `FORBIDDEN`
  becomes `MissingPermission` naming the path, so a PAT that can't read checks shows up as a
  recorded, per-repo permission error rather than a silent gap.
- **Forge kind** is `github` for every project in DE 1/8. The per-project forge setting
  comes with the first non-GitHub adapter (no project-key parsing change, call 9).

## Later steps (each gets its own plan just before it starts)

- **DE 2/8: credentials.** App installation tokens, `forge_accounts`, encrypted
  `forge_credentials` with `AXL_SECRETS_KEY`, per-repo resolution; the transport's
  semaphore and budget become per resolved credential.
- **DE 3/8: decider, executor and comparator,** plus `engine_shadow_diffs` and the shadow
  page. The first rules (CI notes, findings notes, review rounds) run in shadow and start
  writing `engine_actions` and `engine_marks`. `Forge::perform` and `contains` are declared,
  and the `ReviewService` seam parses findings.
- **DE 4/8: the remaining rules in shadow** (stack, conflict, auto-complete and reopen,
  stage advance), plus `Forge::releases` and `deployments`.
- **DE 5/8: webhooks.** `POST /v1/forge/{forge}/webhook`, signature checks,
  `Forge::parse_webhook` to neutral hints, webhook health, and reconcile at 10 min with
  webhooks or 90 s without.
- **DE 6/8: the onboarding CLI.** `axl github app create`, `axl github token`,
  `axl github status`.
- **DE 7/8: cutover.** The `delivery.engine_rules` setting, per-rule switching in the old
  poller, and the marks backfill from `task_prs`.
- **DE 8/8: removal** of the old poller once every rule runs on the engine.
