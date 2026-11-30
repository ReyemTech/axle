# Scoped storage Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement
> this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** every stored row belongs to one scope and every store operation runs in one scope.
SQLite holds one scope and filters every statement. PostgreSQL enforces the boundary with
forced, fail-closed row-level security and composite foreign keys. The `axl` binary keeps
serving one scope, unchanged.

**Architecture:** a `Storage` trait owns the pool and hands out `Store` handles bound to one
`ScopeId`. A handle reaches the database only through `ScopedPool::read()`/`write()`, which
bind the scope (SQLite: `?1`; Postgres: `set_config('axl.scope_id', …, true)`). The `Store`
trait and its callers do not change. Extension points let an embedder supply per-scope
credentials, drive scheduling, archive and offboard scopes.

**Spec:** [`docs/superpowers/specs/2026-11-29-scoped-storage-design.md`](../specs/2026-11-29-scoped-storage-design.md).

## Global Constraints

- Every PR leaves the `axl` server working on an existing database, SQLite and Postgres.
- PRs 2–6 touch `src/store/`: merge one at a time in the order below, stacked with
  `gh stack`, rebasing only the head of the queue. PR 7 touches no store code (the CLI,
  and the scope check in `src/http/`) and can merge at any point.
- Migrations are `YYYYMMDDHHMM_name.sql`, the same name in `migrations/sqlite/` and
  `migrations/postgres/`, stamped when written, after every migration on `main`. PR 3's
  migration is the hot spot: nothing else with a migration stacks above it.
- New store behaviour gets a `store_matrix!` test; cross-scope behaviour gets a
  `pg_scope_matrix!` test (`--features pg-tests`).
- New store methods follow AGENTS.md: trait in `store/mod.rs`, shared types in
  `store/<area>.rs`, bodies in each backend's `<area>.rs`, delegates in each backend's
  `mod.rs` and in `tests/common/pausing_store.rs`.
- The current time comes from `src/clock.rs`, never `now()` in SQL (the UUIDv7 in the
  first migration is the one exception, because no Rust runs there).
- User-visible changes update `docs/` in the same PR (`configuration.md`, `cli.md`,
  `architecture.md`).
- Conventional commits. No AI or tool attribution.

## Review Focus

1. **No path to the raw pool.** `ScopedPool` exposes only `read()` and `write()`; grep for
   `.pool` in `src/store/{sqlite,postgres}` finds nothing outside `ScopedPool` (PR 2).
2. **Fail closed.** Raw SQL as the app role without `axl.scope_id` raises 42501 for every
   statement kind; no test connects as a superuser (PR 4, `rls_unset_scope_raises`).
3. **No cross-scope reference.** Every scoped FK is composite, validated, and the old FK is
   gone (PR 5, `catalogue_fks_are_composite`).
4. **Every SQLite statement filtered** (PR 3, `sqlite_sql_mentions_scope_id`).
5. **Migrations take no long lock** on a populated database: metadata-only `ADD COLUMN`,
   `CONCURRENTLY`, `NOT VALID` then `VALIDATE`, `lock_timeout` (PRs 3 and 5).
6. **The single-scope binary is unchanged:** existing `store_matrix!`, `tests/ui`, HTTP and
   CLI tests pass without edits other than new fields.

## Tasks

### Task 1 (PR 1): spec and plan

**Files:** `docs/superpowers/specs/2026-11-29-scoped-storage-design.md`, this file.

- [x] Spec approved.
- [x] Plan.

### Task 2 (PR 2): `refactor(store): scope-bound store handles`

**Files:** `src/domain.rs`, `src/store/mod.rs`, `src/store/scopes.rs` (new),
`src/store/{sqlite,postgres}/{mod,common}.rs`, every `src/store/postgres/<area>.rs` that
reads on `&self.pool`, `src/store/sqlite/<area>.rs` (move to `read()`/`write()`),
`tests/common/{mod,pausing_store}.rs`, `benches/` or `tests/pg_round_trips.rs` (new).

**Interfaces:**

```rust
pub struct ScopeId(Uuid);
pub struct ScopeInfo { id, name, state: ScopeState, created_at }
pub enum ScopeState { Active, Disabled }
pub enum ScopeKeyKind { Token, EnrollSecret, EnrollUserCode, Hook }
pub enum Isolation { Enforced, Bypassed { role: String } }
#[async_trait] pub trait Storage { scope, scope_by_name, create_scope, list_scopes,
                                   scope_of_key, isolation }
pub async fn open_storage(&Backend) -> StoreResult<Arc<dyn Storage>>;
pub async fn open_store(&Backend) -> StoreResult<Arc<dyn Store>>; // unchanged signature
struct ScopedPool { fn read(&self) -> …; fn write(&self) -> … }
```

In this PR there is no `scopes` table yet: `Storage` serves one fixed in-memory scope, and
`create_scope` returns `SingleScope`. Postgres `read()`/`write()` already call `set_config`
(no policy reads it yet). Advisory locks take the two-key form with the scope.

- [ ] `open_store_is_the_only_scope` (store_matrix): `open_store` and
  `open_storage().scope(default)` see the same rows.
- [ ] `pg_read_sets_scope` (pg-tests): `current_setting('axl.scope_id')` inside `read()` and
  `write()` equals the handle's scope, and is empty on the next checkout.
- [ ] `pg_round_trips`: the single-batch `begin_with` read costs one round trip more than a
  bare query, at most; record the number in the PR.
- [ ] Every existing test passes unchanged.

### Task 3 (PR 3): `feat(store): scopes table, default scope and scope_id columns`

**Files:** `migrations/{sqlite,postgres}/<stamp>_scopes.sql`, `<stamp>_scope_columns.sql`,
`src/store/scopes.rs`, `src/store/{sqlite,postgres}/scopes.rs` (new), every
`src/store/{sqlite,postgres}/<area>.rs` (new `ON CONFLICT` targets; SQLite filters and
binds), `src/store/sqlite/common.rs` (scoped column macros, `ScopedConn`),
`src/store/{sqlite,postgres}/auth.rs` and `enroll` paths (`scope_keys` writes),
`src/store/archive.rs` (implicit `scope_id` column), `tests/store_scope.rs` (new),
`tests/store_archive.rs`, `tests/migrations.rs`.

**Interfaces:** `Storage` backed by the `scopes` table; `scope_keys` written in the same
transaction as a token, enrollment or hook; `StoreError::SingleScope`; the token grants
table (spec §2.2), backfilled with the default scope for every token, read by
`http::scope::granted_scopes` in place of PR 7's single implicit grant.

- [ ] `migrate_creates_default_scope` (store_matrix_raw): a fresh database has one scope
  named `default` with a version-7 UUID.
- [ ] `migrate_backfills_scope_id` (store_matrix_raw): a database seeded at the previous
  version has every row in the default scope and every token hash in `scope_keys`.
- [ ] `scope_keys_follow_tokens` (store_matrix): create, rotate and revoke a token and an
  enrollment; `scope_of_key` matches each time.
- [ ] `one_token_many_granted_scopes`: a token granted two scopes is accepted in each with
  `X-Axl-Scope`, refused with 403 in a third, and refused without the header.
- [ ] `sqlite_second_scope_refused`: `create_scope` on SQLite returns `SingleScope`.
- [ ] `sqlite_insert_without_scope_aborts`, `sqlite_scope_id_never_changes`: the two
  triggers, through raw SQL.
- [ ] `sqlite_sql_mentions_scope_id`: the literal lint over `src/store/sqlite/*.rs`.
- [ ] `every_table_scoped_or_listed`: table inventory, both backends.
- [ ] `archive_round_trip_keeps_rows` still passes, with `scope_id` implicit.
- [ ] Migration on a copy of a real SQLite database: `PRAGMA foreign_key_check` clean.

### Task 4 (PR 4): `feat(store): forced row-level security on PostgreSQL`

**Files:** `migrations/{sqlite,postgres}/<stamp>_scope_rls.sql`, `src/store/postgres/mod.rs`
(migrate with `AXL_MIGRATE_DATABASE_URL`, grants, role check), `src/config.rs`,
`src/main.rs` (warn with one scope), `tests/common/mod.rs` (`axl_test_app` role,
`pg_scope_matrix!`), `tests/store_isolation/` (new, one module per area),
`tests/pg_rls.rs` (new), `docs/configuration.md`.

**Interfaces:** `AXL_MIGRATE_DATABASE_URL`; `Storage::isolation()`; `open_storage` refuses
`Bypassed` with more than one active scope; `create_scope` refuses a second scope when
`Bypassed`.

- [ ] `rls_unset_scope_raises`: raw `SELECT`/`INSERT`/`UPDATE`/`DELETE` as `axl_test_app`
  without a scope each raise 42501.
- [ ] `rls_with_check_rejects_other_scope`: scope A set, explicit `scope_id = B` rejected.
- [ ] `catalogue_rls_forced`: every scoped table forced with an `axl_scope` policy; unscoped
  tables have none.
- [ ] `bypass_role_refused_with_two_scopes`, `bypass_role_warns_with_one`.
- [ ] `migrate_role_split`: migrations as the owner, runtime as a non-owner that cannot
  `DISABLE ROW LEVEL SECURITY`.
- [ ] `scope_isolation_<area>` (pg_scope_matrix) for `tasks`, `messages`, `delivery`,
  `github`, `wake`, `wake_queue`, `workspace`, `settings`, `usage`, `links`, `done_ack`,
  `projects`, `agents`, `auth`, `events`, `delegations`, `hosts`, `archive`, `reservations`:
  B's reads are empty, B's guarded writes on A's ids apply nothing, A is unchanged.
- [ ] The existing pg-tests pass as `axl_test_app`.

### Task 5 (PR 5): `feat(store): composite scope foreign keys on PostgreSQL`

**Files:** `migrations/{sqlite,postgres}/<stamp>_scope_fk_index.sql`, `_scope_fk_add.sql`,
`_scope_fk_validate.sql`, `_scope_fk_drop.sql` (SQLite files are comments),
`tests/pg_rls.rs`, `tests/store_isolation/*` (FK assertions).

- [ ] `catalogue_fks_are_composite`: all 67 scoped FKs are `(scope_id, x)`, validated; no
  single-column FK to a scoped parent remains.
- [ ] `cross_scope_reference_refused` (pg_scope_matrix): B writing A's task id as
  `waiting_task_id`, a link target or a message `task_id` fails with a foreign-key error.
- [ ] `fk_add_times_out_not_blocks`: with a long-running transaction holding a parent, the
  add step fails within `lock_timeout` and a retry succeeds.

### Task 6 (PR 6): `feat(store): extension points for scoped embedders`

**Files:** `src/http/mod.rs` (`AppState::with_github`), `src/main.rs`,
`src/service/wake/mod.rs` (`next_due`), `src/delivery/github/poller.rs` (`cycle_once`,
`CycleReport`), `src/store/archive/merge.rs` and both backends' `MergeDb::max_of`,
`src/store/scopes.rs` and both backends' `scopes.rs` (`disable_scope`, `enable_scope`,
`purge_scope`, `PurgeProgress`), `docs/architecture.md`.

**Interfaces:**

```rust
impl AppState { pub fn with_github(self, read: Arc<dyn GithubCredentials>,
                                   merge: Option<Arc<dyn GithubCredentials>>) -> Self; }
impl WakeService { pub async fn next_due(&self) -> StoreResult<Option<OffsetDateTime>>; }
impl Poller { pub async fn cycle_once(&self, cap: u32) -> CycleReport; }
trait Storage { async fn disable_scope(&self, ScopeId, OffsetDateTime) -> StoreResult<()>;
                async fn enable_scope(&self, ScopeId) -> StoreResult<()>;
                async fn purge_scope(&self, ScopeId, batch: u32) -> StoreResult<PurgeProgress>; }
```

- [ ] `next_due_tracks_reservations` (store_matrix): earliest reservation expiry or queued
  wake; `None` when idle.
- [ ] `cycle_once_respects_cap`: against the GitHub stub, never more than `cap` requests;
  `remaining` and `retry_at` reported.
- [ ] `serve_loops_unchanged`: the binary's ticker and poller behave as before (existing
  poller tests pass).
- [ ] `merge_offsets_clear_other_scopes` (pg_scope_matrix): import into B while A holds
  higher `seq` values; no collision, cursors keep their meaning.
- [ ] `disabled_scope_resolves_nothing` (pg-tests): `scope()` is `None`, `scope_of_key` is
  `None`, the tokens are revoked.
- [ ] `purge_scope_empties_every_table` (pg_scope_matrix): repeated calls end `done`; B has
  no rows in any scoped table; A is unchanged.
- [ ] `last_active_scope_cannot_be_disabled` (store_matrix).
- [ ] `purge_refuses_active_scope` (store_matrix).

### Task 7 (PR 7): `feat(cli): switch between servers and scopes`

**Files:** `src/client/config.rs` (`servers`, `current`, per-server token path, repository
bindings, target resolution), `src/client/api.rs` (`scopes`), `src/cli/server.rs` (new),
`src/cli/mod.rs`, `src/main.rs`, `src/http/scope.rs` (new), `src/http/mod.rs`,
`src/http/v1.rs`, `src/bridge/` and `src/hook/` (read the resolved server and scope, send
`X-Axl-Scope`), `tests/cli_server.rs` (new), `docs/cli.md`, `docs/configuration.md`,
`docs/http-api.md`.

**Model:** one user-level token per server, carrying a set of granted scopes (spec §2.2).
Each request names its scope in `X-Axl-Scope`; the server accepts it only when the token
grants that scope, else 403. With a single grant no header is needed. This PR ships the
check with one implicit grant, the server's `default` scope, behind one function
(`granted_scopes`) that PR 3 backs with the grants table.

**Interfaces:**
- `ClientConfig { current: Option<String>, servers: BTreeMap<String, ServerEntry> }`, one
  token per server; `server_url` stays as the server named `default`.
- `axl server list|add <name> <url>|use <name>`.
- `axl scope list|use <name>` (list from `GET /v1/scopes`); `axl scope bind <name>` pins the
  current repository in `~/.axl/projects.toml`, so its bridge and hooks send that scope.
- `--server` and `--scope` before the command, for that one command.
- Resolution: scope is `--scope`, then the repository binding, then the server's stored
  scope; server is `--server`, then the binding, then `current`.
- Server: `GET /v1/scopes` returns `{"scopes": [{id, name}]}`; the bearer middleware accepts
  `X-Axl-Scope` when it names a granted scope, or is absent with a single grant, and
  otherwise answers 403 `scope_not_granted` / `scope_required` with a message.

- [x] `old_config_still_loads`: a config with only `server_url` loads as one server with its
  single scope and behaves as today.
- [x] `use_switches_bridge_target`: after `axl server use home`, the bridge and hooks talk to
  `home` with `home`'s token and scope.
- [x] `server_flag_overrides_once`: `--server` does not change `current`.
- [x] `unknown_server_names_choices`: the error lists the configured names.
- [x] `ungranted_scope_is_refused_403`: `X-Axl-Scope` naming an ungranted scope is a 403
  with a clear message, on `/v1` and `/mcp`.
- [x] `single_grant_needs_no_header`: a request without `X-Axl-Scope` is accepted.
- [x] `repo_binding_wins_over_current`: in a bound repository, the binding's server and
  scope win over `current`; `--scope` wins over the binding.
- [x] `scopes_route_lists_grants`: `GET /v1/scopes` lists the token's grants.
- `one_token_many_granted_scopes` belongs to PR 3 (Task 3), with the grants table.
