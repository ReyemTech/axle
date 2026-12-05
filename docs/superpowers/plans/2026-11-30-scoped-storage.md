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
5. **Migrations take no long lock** on a populated database (PR 3 builds its indexes plainly
   under `lock_timeout`, see Task 3): metadata-only `ADD COLUMN`,
   `CONCURRENTLY`, `NOT VALID` then `VALIDATE`, `lock_timeout` (PRs 3 and 5).
6. **The single-scope binary is unchanged:** existing `store_matrix!`, `tests/ui`, HTTP and
   CLI tests pass without edits other than new fields and, for tests that seed rows with raw
   SQL, the scope helper (PR 3).

## Tasks

### Task 1 (PR 1): spec and plan

**Files:** `docs/superpowers/specs/2026-11-29-scoped-storage-design.md`, this file.

- [x] Spec approved.
- [x] Plan.

### Task 2 (PR 2): `refactor(store): scope-bound store handles`

> Merged as #74 (`ScopedPool` also has `snapshot()`; the single scope is the in-memory
> constant `single_scope_id()`, which PR 3 replaces).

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

Refreshed 2026-12-04 against `main` at `b03334ac` (v0.1.11). This inventory supersedes the
lists in spec §3.2, §3.3 and §5.4, which were written on 2026-11-29.

#### Table inventory

Every table the migrations create today, both backends (45 data tables, the same set in
`migrations/sqlite/` and `migrations/postgres/`). `stall_dismissals` (202611290508) was
dropped by `202612040432_needs_you_hides.sql` and is gone.

| Area | Tables | `scope_id` |
|---|---|---|
| projects | `projects`, `project_aliases` | scoped |
| auth, hosts | `tokens`, `enrollments`, `host_aliases`, `host_releases`* | scoped (`tokens`: see open question 1) |
| agents, sessions | `agents`, `sessions`, `session_tools`, `session_runtime`*, `agent_cursors` | scoped |
| tasks, links, workspace | `tasks`, `task_projects`, `task_events`, `task_links`, `task_workspaces` | scoped |
| reservations, delegations | `file_reservations`, `delegations` | scoped |
| handoffs | `session_handoffs`* | scoped |
| messages, events | `messages`, `message_recipients`, `outbox` | scoped |
| usage, limits | `usage_records`, `usage_allocations`, `account_limits`*, `session_limit_accounts`* | scoped |
| settings | `settings`, `setting_events`, `server_settings` | scoped |
| wake, wake_queue | `project_wake_settings`, `runners`, `wake_attempts`, `pending_wakes`* | scoped |
| delivery, signals | `project_delivery`, `task_stages`, `delivery_signals`, `delivery_versions`, `delivery_hooks` | scoped |
| github, untracked | `task_prs`, `pending_pr_merges`*, `untracked_prs`*, `review_findings`, `github_cache`, `github_health` | scoped |
| needs_you | `needs_you_hides`* | scoped |

\* added after the spec's list: `pending_wakes` (202611300306), `host_releases`
(202611301500), `session_handoffs` and `session_runtime` (202612011513), `account_limits` and
`session_limit_accounts` (202612011627), `untracked_prs` (202612020551), `pending_pr_merges`
(202612030509), `needs_you_hides` (202612040432). Nine new, one dropped: 37 → 45.

**Scoped: 45. Unscoped: 3 new + 7 system = 10.**

- New, unscoped, no RLS: `scopes`, `scope_keys`, `token_grants` (the grants table of spec
  §2.2: `token_id`, `scope_id REFERENCES scopes`, `granted_at`, PK `(token_id, scope_id)`).
- System: `_sqlx_migrations` (both), `sqlite_sequence`, `messages_fts` and its four shadow
  tables `messages_fts_{config,data,docsize,idx}` (SQLite). A `messages_fts` search always
  joins `messages` and filters on `messages.scope_id`.

No data table is left unscoped. `account_limits` holds readings of a harness account that a
machine may use in two scopes; it is scoped anyway (each scope sees what its own sessions
reported, and its natural key would otherwise be a cross-scope oracle).

Since the spec, SQLite rebuilt `sessions` (202612030541), `task_prs` (202612020551),
`file_reservations` (202612021821) and `pending_wakes` (202612010601). Nothing in PR 3
depends on that, but any later SQLite rebuild of a scoped table must carry `scope_id` and
recreate its two triggers (the inventory test fails otherwise).

#### Keys that become per scope

Rule (spec §3.3): a unique key made only of natural values leads with `scope_id`; a key that
contains a scoped row's UUID is already scope-safe.

| # | Constraint today | Becomes | Postgres | SQLite |
|---|---|---|---|---|
| 1 | `projects.key UNIQUE` (`projects_key_key`) | `UNIQUE (scope_id, key)` | drop + add constraint | **rebuild (risky, see below)** |
| 2 | `projects_local_folder (local_host, local_folder) WHERE local_folder IS NOT NULL` | `(scope_id, local_host, local_folder)`, same `WHERE` | index | index |
| 3 | `agents_identity (project_id, host, harness)` NULLS NOT DISTINCT; SQLite `IFNULL(project_id, '')` | `(scope_id, project_id, host, harness)`; **new vs spec**: `project_id` is nullable, so `(NULL, host, harness)` is a natural key | drop + add constraint, same name (`ON CONFLICT ON CONSTRAINT agents_identity` keeps working) | index |
| 4 | `task_prs_repo_number (repo, number)`, `task_prs_url (url)` | lead with `scope_id` | index | index |
| 5 | `usage_dedupe (harness, dedupe_key)` | `(scope_id, harness, dedupe_key)` | index | index |
| 6 | `settings` PK `(scope, key)` | PK `(scope_id, scope, key)` | drop + add PK | rebuild |
| 7 | `github_cache` PK `key` | PK `(scope_id, key)` | drop + add PK | rebuild |
| 8 | `github_health` PK `scope` | PK `(scope_id, scope)` | drop + add PK | rebuild |
| 9 | `server_settings` PK `id CHECK (id = 1)` | PK `(scope_id, id)`, `CHECK (id = 1)` kept (one row per scope; the archive and the upsert keep `id`) | drop + add PK | rebuild |
| 10 | `account_limits` PK `(host, harness, account_ref, window_minutes)` | PK `(scope_id, host, harness, account_ref, window_minutes)` **new** | drop + add PK | rebuild |
| 11 | `untracked_prs` PK `(repo, number)` | PK `(scope_id, repo, number)` **new** | drop + add PK | rebuild |
| 12 | `needs_you_hides` PK `card_key` | PK `(scope_id, card_key)` **new** (text key) | drop + add PK | rebuild |

Stay global on purpose: `tokens.hash`, `enrollments.secret_hash`, `enrollments.user_code_hash`,
`delivery_hooks.hook_id` (random, mirrored in `scope_keys`), and the identity sequences
`messages.seq`, `outbox.seq`, `setting_events.seq`. UUID-led keys are already safe:
`delegations_call`, `delegations_session_agent`, `pending_wakes_session_{task,inbox}`,
`session_handoffs_live`, `message_recipients_unique`, `delivery_signals_delivery`,
`usage_alloc_key`, `task_links_pair`, and the PKs of `host_aliases`, `review_findings`,
`file_reservations`, `task_stages`, `delivery_versions`, `session_tools`, `session_runtime`,
`session_limit_accounts`, `pending_pr_merges`.

Non-unique indexes that serve whole-table scans gain a leading `scope_id` (drop and
recreate): `enrollments_status_expiry`, `usage_time`, `outbox_unpublished`, `tasks_done`,
`tasks_request_dedupe`, `setting_events_scope`, `project_aliases_key`,
`project_aliases_folder`, `host_releases_host`. New: `projects_scope (scope_id, created_at)`
(`list_projects`), `tokens_scope (scope_id, created_at)` (`list_tokens`),
`delegations_open (scope_id, status)` (`open_delegations`). Check `list_queued` and
`delivery_in_flight` with `EXPLAIN` and add one only if they scan.

#### Migrations

Stamp when the PR is written, after every migration on `main` (today the last is
`202612040432_needs_you_hides.sql`); re-stamp before merge if `main` gained one. Same names in
both directories. Proposed:

1. `202612041815_scopes.sql` (both): `scopes (id, name UNIQUE, state CHECK IN ('active',
   'disabled'), created_at, disabled_at)`, `scope_keys (kind, hash, scope_id; PK (kind,
   hash))`, `token_grants`; inserts `default` with a UUIDv7 built in SQL (Postgres: the bytes of
   `gen_random_uuid()` with the first 48 bits replaced by the millisecond clock and the version
   nibble set to 7; SQLite: the same from `strftime` and `randomblob`). This replaces PR 2's
   in-memory constant `single_scope_id()` (`…7000-8000-…0001`): no row stored that constant,
   so nothing migrates. Backfills `scope_keys` from `tokens.hash` (kind `token`),
   `enrollments.secret_hash` (`enroll_secret`), `user_code_hash` (`enroll_user_code`, where
   not NULL), `delivery_hooks.hook_id` (`hook`), and `token_grants` with every token in
   `default`. Postgres also creates `axl_current_scope()` (spec §5.2).
2. `202612041816_scope_columns.sql`:
   - **Postgres** (one transaction): `SET LOCAL lock_timeout = '5s'`; a `DO` block reads the
     default id and, for each of the 45 tables, `EXECUTE format('ALTER TABLE %I ADD COLUMN
     scope_id uuid NOT NULL DEFAULT %L', t, id)` then `ALTER COLUMN scope_id SET DEFAULT
     axl_current_scope()`. Then the twelve key rewrites and the index changes above, plain
     (not `CONCURRENTLY`; see "Lock safety"). The 45 names are a literal array in the file,
     not read from the catalogue, so a later table is not silently included.
   - **SQLite** (`-- no-transaction`, the 0002/0010/0012 procedure): `PRAGMA foreign_keys =
     OFF`; `BEGIN`; rebuild the eight tables of rows 1 and 6–12 with `scope_id TEXT NOT NULL`
     in the new key (keep every column, `CHECK`, FK and `ON DELETE` of today's definition,
     e.g. `account_limits.session_id … ON DELETE SET NULL`); `ADD COLUMN scope_id TEXT NOT
     NULL DEFAULT ''` plus `UPDATE … SET scope_id = (SELECT id FROM scopes)` on the other 37;
     recreate the indexes; two triggers per table (90): `BEFORE INSERT … WHEN NEW.scope_id =
     ''` → `RAISE(ABORT, 'scope_id is required')`, `BEFORE UPDATE OF scope_id … WHEN
     NEW.scope_id <> OLD.scope_id` → `RAISE(ABORT, 'scope_id never changes')`; `COMMIT`;
     `PRAGMA foreign_key_check`; `PRAGMA foreign_keys = ON`. The `messages_fts_update`
     trigger fires only on `UPDATE OF subject, body`, so the backfill does not reindex.

**Lock safety (Postgres).** `ADD COLUMN … NOT NULL DEFAULT <constant>` is metadata-only on
PG 11+ (verified on the test server, PG 16.15: same `relfilenode`, `attmissingval` set), and
`SET DEFAULT` is catalogue-only. They still take `ACCESS EXCLUSIVE`, held to commit across 45
tables, so `lock_timeout = '5s'` makes a contended start fail and retry instead of queueing
traffic. The `axl` server migrates before it serves and the Helm chart rolls Postgres
deployments with `maxSurge: 0`, so the only competition is outside clients.

`CREATE INDEX CONCURRENTLY` cannot share a file with anything else: sqlx sends a
`-- no-transaction` file as one simple-protocol query, and Postgres runs a multi-statement
simple query as an implicit transaction block ("cannot run inside a transaction block",
verified). So each concurrent build would need its own one-statement migration file (and a
SQLite twin that is a comment). PR 3 therefore builds its indexes plainly, inside the
transaction (`SHARE` lock for the build, under `lock_timeout`), on the grounds above; the
largest are `usage_dedupe`/`usage_time` (`usage_records`) and `outbox_unpublished`. Open
question 2 asks whether to split those three into one-statement `CONCURRENTLY` files.

**Risky migrations.**

- SQLite `projects` rebuild: it is the FK parent of 18 columns across 16 tables. Same
  procedure as 0002/0010; `foreign_key_check` must be clean; run it on a copy of a real database before merge.
- SQLite full-row `UPDATE` of `messages`, `task_events`, `usage_records`, `wake_attempts` and
  `outbox`: inside one `BEGIN … COMMIT` (not autocommit per statement) to keep it fast; time it
  on the real copy and put the number in the PR.
- Postgres `agents_identity` drop/add and the PK swaps run under `lock_timeout`; key rows
  cannot collide because each new key only adds a column.
- After this PR, any Postgres migration that writes rows into a scoped table must set
  `axl.scope_id` per scope (a loop over `scopes` with `set_config(…, true)`), because the
  column default raises without it; after PR 4 RLS requires it for reads too. Add this rule
  to AGENTS.md "Migration versions" in this PR.

#### Code

**Files:** `migrations/{sqlite,postgres}/202612041815_scopes.sql`,
`202612041816_scope_columns.sql`; `src/store/scopes.rs` (table-backed storage replaces the
in-memory `SingleScope` info; `StoreError::SingleScope` stays for a second `create_scope`,
on **both** backends until PR 4 enables Postgres); `src/store/{sqlite,postgres}/scopes.rs`
(`has_key` reads `scope_keys`; `scopes`/`scope_keys`/`token_grants` reads go through a small
unscoped accessor next to `ScopedPool`, the only one, with literals marked
`/* unscoped: … */`); `src/store/{sqlite,postgres}/mod.rs` (bind the scope read from
`scopes` instead of `single_scope_id()`); `src/store/sqlite/scoped_pool.rs` (`ScopedConn`);
`src/store/sqlite/common.rs` (scoped column macros `task_cols!`, `pr_cols!`,
`session_cols!`, `pending_messages!`, `delivery_cols!`, `clear_block!`, `priority_rank!`);
`src/store/archive.rs` and both backends' `archive.rs`; `src/http/scope.rs`
(`granted_scopes` reads `token_grants`); `src/store/mod.rs` (`Storage` method for grants,
e.g. `granted_scopes(token) -> Vec<ScopeInfo>`); `tests/store_scope.rs`,
`tests/store_archive.rs`, `tests/migrations.rs`, `tests/common/mod.rs` (raw-SQL helpers);
`AGENTS.md`, `docs/architecture.md`.

**SQLite filters and binds** (`src/store/sqlite/*.rs`, ~417 `sqlx::query*` calls, ~620 table
references; counts are table-reference lines today): `hosts.rs` 86, `projects.rs` 75,
`tasks.rs` 62, `common.rs` 42, `handoffs.rs` 34, `github.rs` 33, `wake.rs` 32,
`messages.rs` 28, `delivery.rs` 27, `signals.rs` 22, `delegations.rs` 21, `wake_queue.rs` 20,
`usage.rs` 19, `auth.rs` 15, `agents.rs` 13, `archive.rs` 12, `reservations.rs` 11,
`limits.rs` 11, `autonomy.rs` 11, `untracked.rs` 9, `settings.rs` 8, `links.rs` 8,
`metrics.rs` 7, `workspace.rs` 5, `done_ack.rs` 5, `needs_you.rs` 4, `events.rs` 1. Eleven
files build SQL with `format!`/`QueryBuilder` (`archive.rs` 20, `common.rs` 13, `wake.rs` 5,
`delivery.rs` 3, …); those fragments carry the filter too, and the lint cannot see them, so
review them by hand.

**Bind convention.** The scope is `?1`. Today the files mix anonymous `?` and numbered
`?N`; SQLite gives an anonymous `?` the number after the largest seen so far, so `WHERE id =
? AND scope_id = ?1` would bind the id to `?1`. Every statement that gains the filter is
renumbered to `?1` (scope) and `?2…` (caller binds), and the lint also fails a scoped
literal that still contains an anonymous `?`. `ScopedConn::query*` binds `?1` first.

**`ON CONFLICT` targets** (Postgres line / SQLite line, today):

| File | Today | Becomes |
|---|---|---|
| `projects.rs` 297 / 293 | `(key)` | `(scope_id, key)` |
| `github.rs` 59 / 58 | `(key)` (`github_cache`) | `(scope_id, key)` |
| `github.rs` 505 / 495 | `(scope)` (`github_health`) | `(scope_id, scope)` |
| `wake.rs` 202 / 202 | `(id)` (`server_settings`) | `(scope_id, id)` |
| `settings.rs` 119 / 110 | `(scope, key)` | `(scope_id, scope, key)` |
| `usage.rs` 149 / 137 | `(harness, dedupe_key)` | `(scope_id, harness, dedupe_key)` |
| `limits.rs` 49, 195 / 49, 201 | `(host, harness, account_ref, window_minutes)` | lead with `scope_id` |
| `untracked.rs` 79 / 79 | `(repo, number)` | `(scope_id, repo, number)` |
| `needs_you.rs` 21 / 21 | `(card_key)` | `(scope_id, card_key)` |
| `agents.rs` 29 (PG) | `ON CONSTRAINT agents_identity` | unchanged name, redefined constraint |

The other targets name UUID-led keys and stay. Target-less `ON CONFLICT DO NOTHING`
(`tasks.rs` 394/476, `hosts.rs` 117, `handoffs.rs` 124, `delivery.rs` 89, `common.rs` 1270,
`projects.rs` 390, `wake_queue.rs` 257, and twins) still fire on the scoped keys; check each
meant one.

**`scope_keys` and grants writes** (same transaction as the row): `auth.rs` `insert_token`
(key + grant in the handle's scope), `revoke_token` (delete the key), `insert_enrollment`
(secret, and user code when present), `decide_device`/`poll_device` where a user code is set
or a token is minted; `hosts.rs` `replace_token` (new key; the replaced token's key goes when
it is revoked); `signals.rs` `put_hook`/`delete_hook`; archive import of `tokens` (key +
grant in the target scope). `projects.rs` folds move hooks and tokens between projects of
one scope: no key change.

**Archive.** `scope_id` is implicit: export leaves it out, import takes it from the target
handle (SQLite binds `?1`, Postgres the default). `tests/store_archive.rs`'s column check
ignores `scope_id`. `scopes`, `scope_keys`, `token_grants` get `Decision::Skipped` ("the
target's own scopes; import writes keys and grants for imported tokens"). The header records
the source scope's id and name.

**Tests**

- [ ] `migrate_creates_default_scope` (store_matrix_raw): a fresh database has one scope
  named `default` with a version-7 UUID, and the store's handle is bound to it.
- [ ] `migrate_backfills_scope_id` (store_matrix_raw): a database seeded at
  `202612040432` (rows in all 45 tables) has every row in the default scope, every token,
  enrollment and hook key in `scope_keys`, and every token granted `default`.
- [ ] `scope_keys_follow_tokens` (store_matrix): insert, replace and revoke a token; create
  and decide a device enrollment; put and delete a hook. `scope_of_key` matches each time
  (revoked and deleted keys resolve to `None`).
- [ ] `one_token_many_granted_scopes` (`tests/http_v1.rs`): a token granted two scopes (grant
  rows written directly) is accepted in each with `X-Axl-Scope`, refused with 403 in a
  third, and refused without the header.
- [ ] `second_scope_refused` (store_matrix): `create_scope` returns `SingleScope` on both
  backends (Postgres until PR 4).
- [ ] `sqlite_insert_without_scope_aborts`, `sqlite_scope_id_never_changes`: the two
  triggers, through raw SQL, on a sample of tables including a rebuilt one.
- [ ] `sqlite_sql_mentions_scope_id`: the literal lint over `src/store/sqlite/*.rs`, plus no
  anonymous `?` in a scoped literal.
- [ ] `every_table_scoped_or_listed` (both backends): every table has `scope_id NOT NULL`
  (and on SQLite both triggers), or is one of the 10 unscoped tables above.
- [ ] `keys_are_per_scope` (store_matrix_raw): the twelve rewritten keys lead with
  `scope_id` (catalogue / `PRAGMA index_list`).
- [ ] `archive_round_trip_keeps_rows` and `store_archive_merge` pass, with `scope_id`
  implicit.
- [ ] Existing tests that seed rows with raw SQL (`store_delivery`, `store_done_ack`,
  `store_plan`, `store_settings`, `store_wake`, `migrations`, `http_*`, `ui/*`,
  `usage_collect`, …) use a `common` helper that adds the default scope (SQLite trigger) or
  sets `axl.scope_id` (Postgres default); no other edits.
- [ ] Migration on a copy of a real SQLite database: `PRAGMA foreign_key_check` clean;
  timing in the PR.

**Split (recommended).** As one PR this is ~60 files and ~5.5k changed lines (SQL ~1.2k,
store Rust ~3k, tests ~1.3k). Ship it as two stacked PRs:

- **3a `feat(store): scopes table, default scope and scope_id columns`** (~35 files, ~3k
  lines): both migrations, table-backed storage, `token_grants` and `granted_scopes`,
  `scope_keys` writes, every `ON CONFLICT` target, `ScopedConn` and the `?1` convention for
  the 64 SQLite `INSERT`s (the trigger requires them), archive, the raw-SQL test helpers,
  every test above except the lint.
- **3b `refactor(store): explicit scope filters on SQLite`** (~30 files, ~2.5k mechanical
  lines, no migration, no behaviour change with one scope): filters on every
  `SELECT`/`UPDATE`/`DELETE`/`JOIN`, the column macros, the `format!` fragments, and the
  `sqlite_sql_mentions_scope_id` lint.

PR 4 touches only Postgres code and tests, so it does not depend on 3b; stack it on 3b anyway
(one linear stack, 3a → 3b → 4) so the queue stays one line.

### Task 4 (PR 4): `feat(store): forced row-level security on PostgreSQL`

**Files:** `migrations/{sqlite,postgres}/<stamp>_scope_rls.sql` (stamp at build time, after
PR 3's; SQLite file is a comment), `src/store/postgres/mod.rs` (migrate on the migrate pool,
grant, then serve on the runtime pool), `src/store/postgres/scopes.rs` (multi-scope storage:
`create_scope` allowed when `Isolation::Enforced`), `src/store/scopes.rs`, `src/store/mod.rs`
(`open_storage` refusal), `src/config.rs` (`AXL_MIGRATE_DATABASE_URL`), `src/main.rs` (warn
with one scope under a bypassing role), `tests/common/mod.rs` (`axl_test_app`,
`pg_scope_matrix!`), `tests/store_isolation/` (new, `main.rs` + one module per area),
`tests/pg_rls.rs` (new), `docs/configuration.md`, `docs/architecture.md`; optional
`deploy/helm/axle` value for the migrate URL secret (+ `tests/helm.sh`).

**Policy SQL** (one transaction, `SET LOCAL lock_timeout = '5s'`; the 45 tables as a literal
array in a `DO` block, the same list as PR 3's):

```sql
-- axl_current_scope() exists since PR 3: raises 42501 when axl.scope_id is NULL or ''.
ALTER TABLE <t> ENABLE ROW LEVEL SECURITY;
ALTER TABLE <t> FORCE ROW LEVEL SECURITY;           -- the owner is subject too
CREATE POLICY axl_scope ON <t>
  USING (scope_id = axl_current_scope())
  WITH CHECK (scope_id = axl_current_scope());
```

`scopes`, `scope_keys`, `token_grants`, `_sqlx_migrations` get no RLS. Verified on the test
server (PG 16.15, in a rolled-back transaction): with no scope set, `SELECT`, `UPDATE` and
`DELETE` raise 42501 even on an empty table with a `(scope_id, …)` index, and so does the
owner under `FORCE`; an explicit other `scope_id` fails `WITH CHECK` ("new row violates
row-level security policy", also 42501); a non-owner gets "must be owner" on `DISABLE ROW
LEVEL SECURITY`.

**Roles.**

- `AXL_MIGRATE_DATABASE_URL` (optional, Postgres only): when set, `PostgresStore` connects
  a short-lived pool with it, runs `sqlx::migrate!`, then grants to the runtime role (the
  `current_user` of a `DATABASE_URL` connection, quoted with `quote_ident`), and closes it.
  Runtime uses `DATABASE_URL` only and never migrates. When unset, `DATABASE_URL` migrates as
  today (one owner role, still subject to `FORCE`).
- Grants, re-issued at every start (idempotent; skipped when both URLs are the same role):
  `GRANT USAGE ON SCHEMA <current_schema()>`; `GRANT SELECT, INSERT, UPDATE, DELETE ON ALL
  TABLES IN SCHEMA …`; `GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA …` (identity columns);
  `REVOKE INSERT, UPDATE, DELETE ON _sqlx_migrations` (runtime may read it). Never in a
  migration: role names differ per deployment.
- `Storage::isolation()` (exists since PR 2): `rolsuper OR rolbypassrls` for
  `current_user`. `open_storage` refuses `Bypassed` with more than one active scope (error
  names the role and the fix: a `NOSUPERUSER NOBYPASSRLS` runtime role, optionally with
  `AXL_MIGRATE_DATABASE_URL`); `create_scope` refuses a second scope when `Bypassed`;
  `axl serve` logs a warning with one scope.

**Test harness** (`tests/common/mod.rs`). The test server at `localhost:55435` has only the
`postgres` role (superuser and `BYPASSRLS`), so without this every pg-test proves nothing
about RLS.

- Create `axl_test_app NOSUPERUSER NOBYPASSRLS NOLOGIN` once per run, idempotently: a `DO`
  block that catches `duplicate_object` and `unique_violation` (parallel tests race on
  `pg_authid`). Never dropped. `migrate_role_split` also creates `axl_test_owner` the same
  way.
- `pg_store()`: migrate on the admin pool (superuser owns the schema), grant through the
  same function production uses, then open the store on a pool whose `after_connect` runs
  `SET ROLE axl_test_app`. `TestSchema::pool()` (raw interleavings) stays admin and must set
  `axl.scope_id` for writes (PR 3's helper).
- `pg_scope_matrix!(name, |a, b| async move { … })`: one fresh schema, `Storage` as
  `axl_test_app`, `a` = the default scope, `b` = `create_scope("b")`.

**Tests**

- [ ] `rls_unset_scope_raises` (`tests/pg_rls.rs`): raw `SELECT`/`INSERT`/`UPDATE`/`DELETE`
  as `axl_test_app` without a scope each raise 42501, on an empty and a seeded table.
- [ ] `rls_with_check_rejects_other_scope`: scope A set, explicit `scope_id = B` rejected;
  `UPDATE … SET scope_id = B` rejected.
- [ ] `catalogue_rls_forced`: every scoped table has `relrowsecurity`, `relforcerowsecurity`
  and an `axl_scope` policy; the unscoped ones have none.
- [ ] `bypass_role_refused_with_two_scopes`, `bypass_role_warns_with_one`.
- [ ] `migrate_role_split`: migrations as `axl_test_owner`, runtime as `axl_test_app`, which
  cannot `DISABLE ROW LEVEL SECURITY`, `DROP POLICY` or write `_sqlx_migrations`.
- [ ] `create_scope_enabled_when_enforced`: a second scope is created on Postgres;
  `open_store` then returns `SeveralScopes`.
- [ ] `scope_isolation_<area>` (`pg_scope_matrix!`, `tests/store_isolation/<area>.rs`), one
  per store area today (26). A writes with the natural keys B will reuse; from B every read
  is empty or `None`, guarded writes on A's ids apply nothing, A is unchanged afterwards:

  | Area | B's reads / guarded writes on A's rows |
  |---|---|
  | `agents` | `get_agent`, `list_agents`; `upsert_agent` with A's (project key, host, harness) makes B's own |
  | `archive` | `archive_counts`/`archive_export` see only B; import into B leaves A |
  | `auth` | `list_tokens`, `list_pending_enrollments`, `use_token`; `revoke_token`, `cancel_enrollment` on A's ids |
  | `autonomy` | `autonomy_marks`, `autonomy_open_tasks`; `block_for_autonomy` on A's task |
  | `delegations` | `list_delegations`, `open_delegations`, `get_delegation`; `release_delegation`, `delegation_activity` |
  | `delivery` | `delivery_in_flight`, `task_stages`; `advance_stage`, `mark_delivered`, `complete_task` |
  | `done_ack` | `ack_done_tasks` on A's ids |
  | `events` | outbox/`/v1/events` from B sees no A event |
  | `github` | `get_etag` (same key), `github_health`, `task_prs`; `link_pr`, `set_ci`, `record_review`, `start_pr_merge` |
  | `handoffs` | `live_handoff`, `list_handoffs`, `due_handoffs`; `transition_handoff`, `consume_handoff` |
  | `hosts` | `host_uses`, `host_alias`; `rename_host`, `release_host` on A's host name |
  | `limits` | `account_limits`, `session_accounts` (same host/account); `sweep_account_limits` |
  | `links` | `task_links`; `relate_tasks` with A's ids |
  | `messages` | `inbox`, `search_messages`, `get_message`, `unread_count`; `ack_messages`, `mark_read` |
  | `metrics` | `metrics_counts` counts only B |
  | `needs_you` | `needs_you_hides` (same `card_key`); `clear_needs_you_hide` |
  | `projects` | `get_project_by_key` (same key), `list_projects`, `find_local_project`; `rename_project`, `adopt_project` |
  | `reservations` | `live_reservations`; `declare_paths` on A's task |
  | `settings` | `list_settings`, `setting_events`, `server_settings`; `put_setting` with A's key makes B's own |
  | `signals` | `get_version`, `recent_signals`, `hook_by_id`; `claim_signal`, `settle_signal` |
  | `tasks` | `get_task`, `list_tasks`, `claimable_tasks`, `task_by_short_id`; `claim_task`, `transition_task`, `edit_task` |
  | `untracked` | `untracked_prs` (same repo/number); `dismiss_untracked_pr`, `adopt_untracked_pr` |
  | `usage` | `usage_summary`; `insert_usage` with A's dedupe key is not a duplicate in B |
  | `wake` | `wake_settings`, `wake_attempts`, `receiver_lease`; `claim_receiver` on A's session |
  | `wake_queue` | `list_queued`, `pending_wakes`, `wake_candidates`; `reserve_session`, `drop_pending_wake` |
  | `workspace` | `task_workspace`; `record_workspace` on A's task |

  The FK assertion ("a reference to A's id is refused") is added by PR 5.
- [ ] The existing pg-tests pass as `axl_test_app`.

**Size.** ~15 files plus 26 isolation modules, ~3k lines, about two thirds tests (SQL ~200,
`postgres/mod.rs` + `scopes.rs` + config ~400, harness ~250, `pg_rls.rs` ~350, isolation
suite ~1.8k). One PR; if review stalls, the isolation suite can move to a 4b on top.

#### Open questions (owner)

1. **Are tokens scoped or server-level?** Spec §2.2 makes a token user-level with grants in
   several scopes, but §3.2 scopes `tokens`, and `sessions`, `tasks`, `messages`,
   `task_events`, `usage_records`, `enrollments` and `host_aliases` reference `token_id`.
   A token used in a granted non-home scope would create rows there that point at a token
   row RLS hides, and PR 5's composite `(scope_id, token_id)` FK would refuse them.
   *Recommendation:* make `tokens` unscoped (server-level identity, no RLS), keep
   `token_grants` as the access list, filter `list_tokens` by grant, and drop `tokens` from
   PR 5's composite parents (its children keep a single-column FK to an unscoped parent).
   The `axl` binary is unaffected either way (one scope). If you prefer to keep the spec,
   PR 3 ships `tokens` scoped and grants other than the home scope stay embedder-only.
2. **Plain or `CONCURRENTLY` index builds in PR 3?** *Recommendation:* plain, inside the
   migration's transaction under `lock_timeout` (the server migrates before serving, Helm
   rolls with `maxSurge: 0`). `CONCURRENTLY` costs one migration file pair per index.
3. **Should the default scope keep PR 2's fixed id?** PR 2's in-memory scope is
   `00000000-0000-7000-8000-000000000001`; spec decision 2 says a real UUIDv7.
   *Recommendation:* a random UUIDv7 made by the migration, as the spec says (nothing
   persisted the constant).

### Task 5 (PR 5): `feat(store): composite scope foreign keys on PostgreSQL`

> Refreshed 2026-12-04 against main `35f46ce8` (PR 3a #170, 3b #171, RLS #172 merged). The
> inventory below was read from `pg_constraint` after applying every `migrations/postgres`
> file to a throwaway schema on PG 16.15; the lock levels, the `SET NULL (col)` behaviour, the
> FK-to-unique-index target and the `lock_timeout` failure were checked there too (rolled
> back, schema dropped). Owner decision: **tokens are server-level**, so `tokens` is not a
> parent here. This section supersedes the spec's FK count (67) and four-file sequence
> (spec lines 336-350).

**Why.** Foreign-key checks ignore row-level security (Postgres runs RI queries with RLS off).
Under #172, scope B can still insert a row naming A's id: `start_pr_merge(A's task)` lands a
`pending_pr_merges` row keyed by A's `task_id`, which A cannot see and which makes A's own
`ON CONFLICT (task_id) DO NOTHING` a silent no-op (`tests/store_isolation/github.rs` documents
this gap). With `(scope_id, x) → (scope_id, id)`, B's insert is checked against
`(B, A's id)`, which does not exist, and fails with 23503. Verified: a B task with
`waiting_task_id` = A's task and a B `review_findings` row on A's task both fail with
`Key (scope_id, …)=(B, …) is not present`; the same insert against a still single-column FK
(`tasks.project_id` = A's project) is accepted.

#### FK inventory (86 in all)

`a` = NO ACTION (default), `n` = SET NULL, `c` = CASCADE. No FK is deferrable, none has an
`ON UPDATE` action, all are `MATCH SIMPLE`.

**Become composite: 74**, `(scope_id, col) → parent (scope_id, id)` unless noted:

| Parent (new unique index) | # | Children (`table.col`) |
|---|---|---|
| `tasks` | 20 | `delegations.task_id`, `file_reservations.task_id`, `messages.task_id`, `pending_wakes.task_id`, `review_findings.task_id`, `session_handoffs.task_id`, `task_events.task_id`, `task_links.task_id`, `task_links.target_id`, `task_projects.task_id`, `task_prs.task_id`, `task_prs.stacked_on_task`, `tasks.parent_id`, `tasks.origin_task_id`, `tasks.waiting_task_id`, `task_stages.task_id`, `task_workspaces.task_id`, `untracked_prs.adopted_task`, `usage_allocations.task_id`, `wake_attempts.task_id` |
| `projects` | 18 | `agent_cursors`, `agents`, `delegations`, `delivery_hooks`, `delivery_signals`, `delivery_versions`, `messages`, `outbox`, `project_aliases`, `project_delivery`, `project_wake_settings`, `session_handoffs`, `task_projects`, `task_prs`, `tasks`, `untracked_prs`, `usage_records` (all `.project_id`), `projects.merged_into` |
| `sessions` | 17 | `account_limits.session_id` **(n)**, `delegations.session_id`, `message_recipients.acked_by_session_id`, `message_recipients.recipient_session_id`, `messages.from_session_id`, `pending_wakes.session_id`, `session_handoffs.session_id`, `session_handoffs.to_session_id`, `session_limit_accounts.session_id` **(c)**, `session_runtime.session_id`, `session_tools.session_id`, `task_events.actor_session_id`, `tasks.created_by_session_id`, `tasks.owner_session_id`, `task_workspaces.pin_session`, `usage_records.session_id`, `wake_attempts.session_id` |
| `agents` | 14 | `agent_cursors.agent_id`, `agents.merged_into`, `delegations.agent_id`, `file_reservations.agent_id`, `message_recipients.recipient_agent_id`, `messages.from_agent_id`, `pending_wakes.from_agent_id`, `session_handoffs.agent_id`, `sessions.agent_id`, `task_events.actor_agent_id`, `tasks.created_by_agent_id`, `tasks.owner_agent_id`, `usage_records.agent_id`, `wake_attempts.from_agent_id` |
| `messages` | 2 | `message_recipients.message_id`, `messages.reply_to` |
| `runners` | 1 | `wake_attempts.runner_id` |
| `usage_records` | 1 | `usage_allocations.usage_id` |
| `task_prs` `(scope_id, task_id, url)` | 1 | `pending_pr_merges (scope_id, task_id, pr_url)` **(c)** |

**Stay single-column: 12**, parent unscoped: 10 to `tokens` (`enrollments`, `host_aliases`,
`host_releases`, `messages`, `sessions`, `task_events`, `tasks`, `token_grants`,
`usage_records` `.token_id`, and `tokens.replaced_by`) and 2 to `scopes` (`scope_keys`,
`token_grants` `.scope_id`).

**Special:**
- `account_limits.session_id ON DELETE SET NULL` becomes `ON DELETE SET NULL (session_id)`:
  a bare `SET NULL` on a composite FK would null `scope_id` too (NOT NULL → the delete fails).
  Column lists need PG 15; the floor is already PG 15 because `0001_init.sql` uses
  `UNIQUE NULLS NOT DISTINCT` (CI runs 17, local tests 16). Verified: deleting the session
  nulls `session_id` and keeps `scope_id`. Document "PostgreSQL 15 or later" in
  `docs/configuration.md` in this PR (it is not stated anywhere today).
- `pending_pr_merges → task_prs` is already two-column; it gains `scope_id` as a third
  column and keeps `ON DELETE CASCADE`.
- Self-references (`agents.merged_into`, `projects.merged_into`, `messages.reply_to`,
  `tasks.parent_id/origin_task_id/waiting_task_id`) need nothing extra: same table, same scope.
- Nullable FK columns stay unchecked when null (`MATCH SIMPLE`), as today; `scope_id` is
  `NOT NULL` everywhere.

**Parents: 8 new unique indexes, no PK change.** A foreign key may reference a plain unique
index (no constraint needed; verified). `tasks_scope_id_key`, `projects_scope_id_key`,
`sessions_scope_id_key`, `agents_scope_id_key`, `messages_scope_id_key`,
`runners_scope_id_key`, `usage_records_scope_id_key` on `(scope_id, id)`, and
`task_prs_scope_key` on `(scope_id, task_id, url)`. Keep the `id` PKs: lookups by id and the
archive merge rely on them, and swapping a PK means dropping every FK that depends on it
first. No child-side indexes: the RI check on a parent delete is `scope_id = $1 AND col = $2`,
which the existing `(col)` indexes serve.

#### Migrations (3 file pairs)

The SQLite twins are comment-only files (same names, `tests/migrations.rs` requires parity):
a SQLite database holds one scope (`create_scope` returns `SingleScope`), so a cross-scope
reference cannot exist, and making its FKs composite would mean rebuilding ~35 tables.

Stamps (UTC, written 2026-12-04 22:08; they only depend on `202612042025_scope_rls`, already
on main): `202612042210_scope_fk_parents.sql`, `202612042211_scope_fk_swap.sql`,
`202612042212_scope_fk_validate.sql`. Each starts `SET LOCAL lock_timeout = '5s';`; a
contended start fails with 55P03 and the server/pod restarts and retries (PR 3 model:
migrate before serving, Helm `maxSurge: 0`).

1. **`_scope_fk_parents`**: the 8 `CREATE UNIQUE INDEX`, built plainly in the transaction
   (PR 3 decision). Lock: `SHARE` on each parent for the build (reads go on, writes wait).
   Largest: `usage_records`, `messages`.
2. **`_scope_fk_swap`**: one `DO` block over a literal array of the 74
   `(child, cols, parent, parent cols, on delete)` tuples (a later FK is not silently
   included). For each: `DROP CONSTRAINT <name>` then `ADD CONSTRAINT <same name> FOREIGN KEY
   (scope_id, col) REFERENCES parent (scope_id, id) [ON DELETE …] NOT VALID`. Locks (checked
   in `pg_locks`): the drop takes `ACCESS EXCLUSIVE` on child and parent; the add takes
   `SHARE ROW EXCLUSIVE` on both. All metadata-only, milliseconds, but held to commit across
   ~40 tables, hence `lock_timeout`. Dropping and adding in one transaction keeps the names
   (no code matches FK names; error text stays stable) and leaves no window without a check:
   a `NOT VALID` FK is enforced for every new or updated row at once. This replaces the old
   plan's separate add and drop files: they would need temporary names, two RI triggers per
   write in between, and the files run back to back at one start anyway.
3. **`_scope_fk_validate`**: `ALTER TABLE … VALIDATE CONSTRAINT` for the 74 (same literal).
   Locks: `SHARE UPDATE EXCLUSIVE` on the child (reads and writes continue) and `ROW SHARE`
   on the parent; it scans each child. In its own file so step 2's exclusive locks are
   released before the scans. If an embedder already wrote a cross-scope row (only possible
   on unreleased main since #172; v0.1.11 has no scope migrations), validation fails naming
   the constraint and key, and the server does not start; that is the intended outcome.

> **As built.** Stamped `202612050229_scope_fk_parents`, `202612050230_scope_fk_swap`,
> `202612050231_scope_fk_validate`. `VALIDATE CONSTRAINT` runs its check query as the
> migrating role under that role's row-level security: an owner under `FORCE` checks only the
> bound scope's rows (none bound: 42501) and still marks the key valid (verified on PG 16.15).
> So a role that does not bypass row-level security lifts `FORCE` from child and parent around
> each `VALIDATE` and restores it in the same transaction (ACCESS EXCLUSIVE until commit); a
> superuser or `BYPASSRLS` role validates with the weak locks above. `insert_task` with a
> parent in A and a `waiting_task_id` transition onto A's task are answered by their RLS
> pre-checks (`ProjectMismatch`, `None`); the 23503 paths tested are `start_pr_merge`,
> `insert_message`, `insert_task` with A's `origin_task_id` or project, and a raw
> `waiting_task_id` update.

#### Store and test-harness changes

- **No insert changes.** Every insert takes `scope_id` from the column default
  (`axl_current_scope()`), so the composite FK compares against the transaction's scope.
- **Archive import unchanged:** rows carry no `scope_id` and all land in the importing scope;
  the parent-first order and `relink` UPDATEs already satisfy immediate FKs.
- **No error mapping.** A cross-scope id surfaces as `StoreError::Database` (23503) only on
  store paths with no RLS-filtered pre-check (`start_pr_merge`, `insert_message`, a
  `waiting_task_id` transition, `insert_task` parent/project); services resolve ids first and
  answer not-found. The DETAIL shows the caller's own scope and the id it sent, nothing of A.
- `tests/store_archive_merge.rs` `foreign_keys()`: `key_column_usage` now yields a
  `scope_id` row per FK; skip `scope_id` (else `every_reference_is_inventoried` panics on
  `tasks.scope_id`).
- `tests/store_isolation/github.rs`: replace the gap comment; assert B's `start_pr_merge` on
  A's task errs and A's own `start_pr_merge` then returns `true`.
- AGENTS.md "Migration versions": a new FK to a scoped table is `(scope_id, col) → (scope_id,
  id)` with a parent unique index, and a `SET NULL` names its column.
- `docs/architecture.md` (scoping section): one paragraph on composite FKs;
  `docs/configuration.md`: PG 15 floor.

**Files:** `migrations/{sqlite,postgres}/202612042210_scope_fk_parents.sql`,
`202612042211_scope_fk_swap.sql`, `202612042212_scope_fk_validate.sql`, `tests/pg_rls.rs`,
`tests/store_isolation/{github,links,messages,tasks}.rs`, `tests/store_archive_merge.rs`,
`AGENTS.md`, `docs/architecture.md`, `docs/configuration.md`.

- [ ] `catalogue_fks_are_composite` (pg-tests, `pg_rls.rs`): every FK whose parent has
  `scope_id` leads with `scope_id` on both sides and is `convalidated`; exactly 74 of them
  (a literal, so a new FK is a conscious change); the only single-column FKs are the 12 to
  `tokens`/`scopes`; `account_limits_session_id_fkey` is `SET NULL (session_id)`.
- [ ] `cross_scope_reference_refused` (pg_scope_matrix): with A holding a project, task, PR
  and session, B gets a 23503 `StoreError::Database` for `start_pr_merge(A's task)` (then
  A's `start_pr_merge` returns `true`), a transition blocking B's task with
  `waiting_task_id` = A's task, `insert_message` with `task_id` = A's task, and
  `insert_task` with `parent_id` = A's task; `relate_tasks` with A's task as link target
  still answers `UnknownTarget` (pre-check, unchanged). A's rows are unchanged throughout.
- [ ] `set_null_keeps_scope` (store_matrix): deleting a session (via the store path that
  prunes sessions, or raw SQL in the PG arm) nulls `account_limits.session_id` and keeps
  the row in its scope.
- [ ] `fk_add_times_out_not_blocks` (pg-tests): a second connection holds `ROW EXCLUSIVE` on
  `tasks` (an open write transaction); running the swap file's SQL fails with 55P03 within
  `lock_timeout` (verified: ~1.0 s at `1s`), not queued; after release a retry succeeds.
- [ ] `validate_reports_cross_scope_row` (pg-tests): on a schema migrated to
  `202612042025`, plant a B row naming A's task (owner role, scope bound per insert), run
  the remaining migrations: the validate step fails naming the constraint; nothing after it
  is applied.
- [ ] `every_reference_is_inventoried` and the existing isolation suite pass unchanged apart
  from the `github.rs` assertion above.

**Size.** ~10 files, ~700 lines: SQL ~250 (the 74-tuple literal twice), tests ~400, docs and
AGENTS ~50. One PR, no split; it touches no store code.

#### Open questions (owner)

1. **Three files (index → swap → validate) instead of four (index → add → validate →
   drop)?** *Recommendation:* three; dropping and re-adding under the same name in one
   transaction leaves no unchecked window and avoids temporary names.
2. **Plain or `CONCURRENTLY` for the 8 parent indexes?** *Recommendation:* plain, as PR 3
   decided; `CONCURRENTLY` costs 8 more one-statement file pairs for a build that runs before
   the server serves.
3. **Map 23503 to `NotFound` on the unguarded store paths?** *Recommendation:* no; services
   already pre-check under RLS, the FK is a backstop, and a raw database error makes a
   missing guard visible in tests rather than hiding it.

### Task 6 (PR 6): `feat(store): extension points for scoped embedders`

> Refreshed 2026-12-05 against main `b9c5f94e` (PR 3a #170, 3b #171, RLS #172, composite FKs
> #178 merged; #179 in the queue touches `src/store/` tasks code and `store::Cover` only).
> The index and FK facts below were read from `pg_catalog` after applying every
> `migrations/postgres` file to a throwaway schema on PG 16.15 (schema dropped). This section
> supersedes spec §6.1–§6.4 where they differ; the differences are called out.

#### Inventory: what exists, what is missing, what PRs 3–5 changed

| Item | Today on main | Missing | Changed by PRs 3–5 |
|---|---|---|---|
| `AppState::with_github` | No such builder. `AppState::new` (`src/http/mod.rs`) reads `config.github.token`/`merge_token`: `poller` handle when a token is set, `merger` = `GithubClient` over `PurposeTokens` when both are. `start_github_poller` (`src/main.rs`) builds a second client over `StaticToken(read)`. `src/ui/delivery.rs:56` decides "GitHub source on" from `config.github.token`. The seam `GithubCredentials::token_for(repo, purpose)` (`src/delivery/github/credentials.rs`) exists. | The builder, one place that holds the providers, a poller constructor that uses them, and the UI reading that place instead of the config. | Nothing in the store. Per-scope `AppState` (spec §2.1) is what makes a per-scope provider meaningful. |
| `WakeService::next_due` | `tick()` (`src/service/wake/mod.rs`) = `expire_receivers`, `expire_reservations`, `fire_all_pending`, `place_queued`; `spawn_ticker` runs it every `TICK` (15 s) and flushes deferred wakes `SETTLED_FLUSH` after an in-memory `settled` notify. | `next_due` and the store read it needs. | **Since the spec, `axl serve` runs four loops, not two:** the wake ticker, `HandoffService::spawn_ticker` (+ `spawn_subscriber` on the bus) and `AutonomyService::spawn_ticker`, each with a public `tick()`, and the GitHub poller. An embedder must drive all of them; see `AppState::tick_once` below. |
| `Poller::cycle_once` / `CycleReport` | `Poller::cycle()` (`src/delivery/github/poller.rs`) runs one cycle under `cycle_cap(remaining/10, AXL_GITHUB_MAX_REQUESTS)`. `CycleReport { requests, not_modified, deferred }`. The backoff (`budget::Backoff::until`) and `client.rate()` (`remaining`, `reset`) are private state. | A caller-supplied cap, and `remaining` / `retry_at` in the report. | None. |
| `MergeDb::max_of` | Both backends: `MAX(col)` of the table. Postgres: RLS shows only the bound scope's rows. SQLite: filtered by `scope_pred`. | Postgres must clear every scope's `seq`; the plain (non-merge) import applies no offset at all. | **Known gap (PR 4):** `messages.seq` (`GENERATED ALWAYS AS IDENTITY UNIQUE`) and `setting_events.seq` (identity PK) are database-wide. A merge into B while A holds higher `seq` takes offset = B's max and fails with 23505; a plain import into an empty B keeps the source `seq` verbatim and fails the same way whenever A used those numbers. Both fail cleanly (one transaction), but always fail once A has mail. The end-of-import `setval(GREATEST(...))` (Postgres `archive_import`) is already scope-safe. `lock_for_import` takes `EXCLUSIVE` on every exported table and the outbox, database-wide, so no other scope can call `nextval` during an import: reading the sequence there is race-free. |
| `disable_scope` / `enable_scope` / `purge_scope` / `PurgeProgress` | None. `scopes` already has `state ('active'\|'disabled')` and `disabled_at` (PR 3, `202612041834_scopes.sql`). `Storage::scope` already returns `None` for a disabled scope; `token_scopes` already filters `s.state = 'active'`; `open_storage` already counts disabled scopes for the bypass refusal. `scope_of_key` (`key_scope`) does **not** check state; `use_token` checks only the grant. | The three methods, two error variants, the state checks in `key_scope` and `use_token`, purge order, and indexes that make purge cheap. | **Tokens are server-level (PR 3 owner decision):** a token can be granted several scopes, so the spec's "its tokens are revoked" on disable would cut it off from scopes that stay active. **Composite FKs (PR 5):** a purge must delete children before parents and clear self-references first; FK checks ignore RLS, so every purge statement filters `scope_id = $1` explicitly. **RLS (PR 4):** purge runs on a handle rebound to the disabled scope (`axl.scope_id` = it), so the runtime role sees and deletes exactly that scope's rows; it needs `DELETE`, which PR 4's grants give the runtime role on every table. **No owner role is needed** (no `TRUNCATE`, no DDL, no RLS change). **Indexes:** 22 scoped tables have no index leading with `scope_id`, and 26 composite-FK child columns have no index at all, so a batched `DELETE … WHERE scope_id = $1 LIMIT n` and each parent delete's RI lookup would scan whole shared tables (see the migration). |

#### Design

**6.1 Per-scope credentials.**

```rust
// src/delivery/github/credentials.rs
/// Read and merge providers for one scope.
#[derive(Clone)]
pub struct GithubProviders { pub read: Arc<dyn GithubCredentials>,
                             pub merge: Option<Arc<dyn GithubCredentials>> }
/// `Read` from `read`, `Merge` from `merge` (`None` without one): what the merger client uses.
pub struct ByPurpose(pub GithubProviders);   // impl GithubCredentials

// src/http/mod.rs
pub struct AppState { …, pub github: Option<GithubProviders>, … }
impl AppState {
    /// Replaces the GitHub credentials of this scope's state: sets `github`, a fresh
    /// `poller` handle, and `merger` (a client over `ByPurpose`) when `merge` is given, else
    /// `None`. Call before starting the poller.
    pub fn with_github(self, read: Arc<dyn GithubCredentials>,
                       merge: Option<Arc<dyn GithubCredentials>>) -> Self;
}

// src/delivery/github/poller.rs
impl Poller {
    /// A poller over `state.github.read`; `None` when the state has no GitHub provider.
    pub fn from_state(state: &AppState, log: LogSink) -> Option<Self>;
}
```

`AppState::new` keeps its signature and, when `AXL_GITHUB_TOKEN` is set, ends with
`with_github(StaticToken(read), merge.map(StaticToken))` so the binary behaves exactly as
today (merger only with both tokens). `start_github_poller` uses `Poller::from_state` (it
keeps its log lines). `src/ui/delivery.rs` reads `state.github.is_some()`. Keep the spec's
two-provider signature (open decision 1).

**6.2 Scheduling.**

```rust
// src/store/mod.rs (wake_queue area), body in {sqlite,postgres}/wake_queue.rs
/// The earliest timer in this scope the wake ticker acts on: a receiver lease end
/// (`sessions.receiver_until`, `receiver_id` set), a reservation end (`wake_until`), or the
/// lease expiry of a sanctioned `claimed`/`planning` task. `None` when there is none. May be
/// in the past (already due).
async fn wake_due_at(&self) -> StoreResult<Option<OffsetDateTime>>;

// src/service/wake/mod.rs
impl WakeService {
    /// When `tick` next has timed work: `wake_due_at`, or the pending settled flush
    /// (`settled_at + SETTLED_FLUSH`, now kept in memory next to the `settled` notify).
    /// Work that waits on an event (a session going idle, a new task) is routed when the
    /// event arrives; queued tasks with no free session are retried by `tick`, so a caller
    /// ticks at least every `TICK` regardless (`min(next_due, last_tick + TICK)`).
    pub async fn next_due(&self) -> StoreResult<Option<OffsetDateTime>>;
}

// src/http/mod.rs
impl AppState {
    /// One pass of every per-scope loop `axl serve` runs on a timer: wake, handoff,
    /// autonomy (in that order; the first error is returned after all three ran).
    pub async fn tick_once(&self) -> StoreResult<()>;
}

// src/delivery/github/poller.rs
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CycleReport { pub requests: u32, pub not_modified: u32, pub deferred: u32,
                         /// `x-ratelimit-remaining` after the cycle (`None` once reset passed).
                         pub remaining: Option<u32>,
                         /// When the token may next be used: the backoff's end, else the rate
                         /// limit's reset when `remaining` is 0; `None` when usable now.
                         pub retry_at: Option<OffsetDateTime> }
impl Poller {
    /// One cycle under `min(cap, cycle_cap(remaining, AXL_GITHUB_MAX_REQUESTS))` requests.
    pub async fn cycle_once(&self, cap: u32) -> CycleReport;
    pub async fn cycle(&self) -> CycleReport { self.cycle_once(u32::MAX).await } // unchanged
}
```

`wake_due_at` is a new `Store` method: trait in `store/mod.rs`, bodies in both
`wake_queue.rs`, delegates in both `mod.rs`, `src/store/metered.rs`,
`tests/common/pausing_store.rs`. SQLite statement carries `scope_id = ?1` (the lint).
`handoff.spawn_subscriber` stays a bus subscriber task per `AppState` (event-driven, no
timer); documented, not changed.

**6.3 Archive offsets.**

- `MergeDb::max_of` doc becomes "the highest value of `col` any scope has used". Postgres:
  `SELECT GREATEST(COALESCE(MAX(col), 0), COALESCE(pg_sequence_last_value(
  pg_get_serial_sequence('<t>', '<col>')::regclass), 0))::int8 FROM <t>` (the runtime role
  has `USAGE, SELECT` on sequences since PR 4; it runs under `lock_for_import`'s locks).
  SQLite: unchanged (one scope, so its `MAX` is every scope's).
- New `pub struct SeqShift { pub message: i64, pub setting: i64 }` in
  `src/store/archive/merge.rs` with `SeqShift::read(db: &mut dyn MergeDb)` and
  `apply(&self, table, row)` (shifts `messages.seq`, `agent_cursors.acked_seq`,
  `setting_events.seq`). `Merger` uses it in place of its two offset fields (report fields
  unchanged). Both backends' `archive_import` also read and apply it on the **plain** path
  (`plan.merge == None`), after `adjust_on_import`. With one scope and an empty target the
  shift is 0, so `axl move` output is unchanged.

**6.4 Offboarding.**

```rust
// src/store/mod.rs, trait Storage (+ TableScopes in src/store/scopes.rs,
// ScopeBackend methods in {sqlite,postgres}/scopes.rs). Storage is not metered or paused,
// so no delegates there.
/// Sets `state = 'disabled'`, `disabled_at = now`. From then on `scope()` and
/// `scope_of_key` answer `None`, `token_scopes` omits it, and `use_token` refuses in it,
/// so a held handle stops authenticating too. Keys, grants, tokens and rows stay, so it is
/// reversible. `LastActiveScope` for the last active scope; `NotFound("scope")`; a no-op
/// when already disabled.
async fn disable_scope(&self, scope: ScopeId, now: OffsetDateTime) -> StoreResult<()>;
/// Back to `active`, `disabled_at = NULL`; a no-op when active; `NotFound("scope")`.
async fn enable_scope(&self, scope: ScopeId) -> StoreResult<()>;
/// A handle on a disabled scope, for a final `archive_export` before purging; `None` when
/// the scope is active or missing.
async fn disabled_scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>>;
/// Deletes up to `batch` rows of a disabled scope in one short transaction, children
/// first. When every scoped table is empty, the same call removes the scope's `scope_keys`
/// and `token_grants`, revokes (`revoked_at = now`) tokens left with no grant, re-points the
/// `scope_keys` token row of a token still granted elsewhere to its oldest other active
/// grant, and deletes the `scopes` row: `done`. A missing scope is `done` (idempotent).
/// `ScopeActive` for an active scope.
async fn purge_scope(&self, scope: ScopeId, batch: u32, now: OffsetDateTime)
    -> StoreResult<PurgeProgress>;

// src/store/scopes.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgeProgress { pub deleted: u64, pub done: bool }
/// Child-first delete order of the 44 scoped tables (read from the FK graph after PR 5).
pub const PURGE_ORDER: [&str; 44] = [
    // no scoped table references these
    "account_limits", "agent_cursors", "delegations", "delivery_hooks", "delivery_signals",
    "delivery_versions", "enrollments", "file_reservations", "github_cache", "github_health",
    "host_aliases", "host_releases", "message_recipients", "needs_you_hides", "outbox",
    "pending_pr_merges", "pending_wakes", "project_aliases", "project_delivery",
    "project_wake_settings", "review_findings", "server_settings", "session_handoffs",
    "session_limit_accounts", "session_runtime", "session_tools", "setting_events",
    "settings", "task_events", "task_links", "task_projects", "task_stages",
    "task_workspaces", "untracked_prs", "usage_allocations", "wake_attempts",
    "messages", "runners", "task_prs", "usage_records",
    "tasks", "sessions", "agents", "projects",
];
/// Self-references nulled (in batches, counted in `deleted`) before a table's deletes start.
pub const PURGE_SELF_REFS: [(&str, &[&str]); 4] = [
    ("messages", &["reply_to"]),
    ("tasks", &["parent_id", "origin_task_id", "waiting_task_id"]),
    ("agents", &["merged_into"]), ("projects", &["merged_into"]),
];
// StoreError: LastActiveScope ("the last active scope cannot be disabled"),
//             ScopeActive ("disable the scope before purging it").
```

Postgres bodies (`src/store/postgres/scopes.rs`):

- `disable_scope`: one transaction: `SELECT id FROM scopes WHERE state = 'active' ORDER BY id
  FOR UPDATE` (serialises concurrent disables, so two cannot leave zero active), refuse when
  `scope` is the only one, then the guarded `UPDATE … WHERE id = $1 AND state = 'active'`.
- `enable_scope`: `UPDATE scopes SET state = 'active', disabled_at = NULL WHERE id = $1`
  (after a `FOR UPDATE` read, so it waits for a purge batch in flight).
- `key_scope` (both backends): `JOIN scopes s ON s.id = k.scope_id AND s.state = 'active'`.
- `use_token` (both backends' `auth.rs`): add `AND EXISTS (SELECT 1 FROM scopes s WHERE
  s.id = <current scope> AND s.state = 'active')`.
- `purge_scope`: on `self.rebound(scope)`'s `write()`: `SET LOCAL lock_timeout = '5s'`
  (contention returns 55P03 as `StoreError::Database`; the caller retries), `SELECT state
  FROM scopes WHERE id = $1 FOR UPDATE` (serialises purge calls and `enable_scope`), then for
  each table in `PURGE_ORDER` while budget remains: for a `PURGE_SELF_REFS` table, `UPDATE t
  SET c… = NULL WHERE ctid IN (SELECT ctid FROM t WHERE scope_id = $1 AND (c1 IS NOT NULL OR
  …) LIMIT $n)` until none is left; then `DELETE FROM t WHERE ctid IN (SELECT ctid FROM t
  WHERE scope_id = $1 LIMIT $n)`. Every statement names `scope_id = $1` (RLS is the second
  wall, and the only one a bypassing role lacks). `account_limits`' `SET NULL (session_id)`
  and the two `CASCADE`s never fire, since children go first. Then the final step above.
- SQLite (`src/store/sqlite/scopes.rs`): holds one scope, which is always the last active
  one, so `disable_scope` returns `LastActiveScope`, `enable_scope` is a no-op,
  `disabled_scope` is `None`, `purge_scope` returns `ScopeActive` (or `done` for an unknown
  id). Same errors as Postgres for the same states; no purge SQL (open decision 4).

**Stale handles.** An embedder stops the scope's `AppState` (tickers, poller, SSE) before
purging. `use_token` already refuses requests in a disabled scope; a write by a loop still
running is deleted by a later purge call, but one that commits after the final call is left
with the deleted scope's id. Documented in `docs/architecture.md`; no guard on every write.

#### Migration (1 file pair)

`migrations/{sqlite,postgres}/202612050357_scope_purge_indexes.sql`, stamped after
`202612050231_scope_fk_validate` (depends only on main). SQLite twin is comment-only (one
scope; never purged). Postgres: `SET LOCAL lock_timeout = '5s';` then plain `CREATE INDEX`
(PR 3 decision: `SHARE` lock during the build, before the server serves):

- `(scope_id)` on the 22 scoped tables with no index leading with it: `agent_cursors`,
  `delivery_hooks`, `delivery_signals`, `delivery_versions`, `file_reservations`,
  `message_recipients`, `pending_pr_merges`, `pending_wakes`, `project_delivery`,
  `project_wake_settings`, `review_findings`, `session_handoffs`, `session_limit_accounts`,
  `session_runtime`, `session_tools`, `task_events`, `task_links`, `task_projects`,
  `task_stages`, `task_workspaces`, `usage_allocations`, `wake_attempts`; named
  `<table>_scope_id`. This makes each batch's `ctid` subquery an index range, and, because
  children are purged first, makes every parent row's RI lookup (`scope_id = $1 AND col =
  $2`) hit an empty range instead of scanning the shared child table (26 child columns have
  no index of their own, e.g. `task_events.actor_session_id`, `messages.from_agent_id`).
- `tasks_origin_task ON tasks (origin_task_id) WHERE origin_task_id IS NOT NULL`: the one
  unindexed self-reference on a large table (nulled first, so the RI lookup is an empty
  partial index). `projects.merged_into` is small; left alone.

AGENTS.md "Migration versions": a new scoped table gets an index leading with `scope_id`.

#### Files

`src/delivery/github/credentials.rs`, `src/delivery/github/poller.rs`, `src/http/mod.rs`,
`src/main.rs`, `src/ui/delivery.rs`, `src/service/wake/mod.rs`, `src/store/mod.rs`,
`src/store/scopes.rs`, `src/store/metered.rs`, `src/store/{sqlite,postgres}/{mod,scopes,
wake_queue,auth,archive}.rs`, `src/store/archive/merge.rs`,
`migrations/{sqlite,postgres}/202612050357_scope_purge_indexes.sql`,
`tests/common/{mod,pausing_store}.rs`, `tests/github_poller.rs`, `tests/store_wake.rs`,
`tests/wake_deferred.rs`, `tests/store_scope.rs`, `tests/pg_rls.rs`,
`tests/store_isolation/{main,archive,offboard}.rs` (`offboard.rs` new), `AGENTS.md`,
`docs/architecture.md`, `docs/delivery.md` (GitHub credentials seam, one paragraph).

#### Steps

- [ ] Credentials: `GithubProviders`, `ByPurpose`, `AppState.github`, `with_github`,
  `Poller::from_state`; `AppState::new` and `start_github_poller` go through them;
  `src/ui/delivery.rs` reads `state.github`.
- [ ] `with_github_replaces_static_tokens` (`tests/github_poller.rs`): state built with no
  `AXL_GITHUB_TOKEN`, then `with_github(recording provider, None)`: `Poller::from_state` is
  `Some`, every stub request carries the provider's per-repo token, `merger` is `None`;
  with a merge provider `merger` is `Some` and a merge asks it for `TokenPurpose::Merge`.
- [ ] `no_github_without_provider`: no token, no `with_github`: `github`, `poller`,
  `merger` and `Poller::from_state` are all `None` (the binary's "source off").
- [ ] Scheduling: `wake_due_at` (both backends + delegates), `WakeService::next_due` with
  the in-memory settled time, `AppState::tick_once`, `CycleReport.remaining/retry_at`,
  `cycle_once(cap)`, `cycle()` delegating.
- [ ] `wake_due_at_tracks_timers` (store_matrix, `tests/store_wake.rs`): `None` when idle;
  then each of a receiver lease, a reservation and a claimed task's lease alone is
  reported; with all three the earliest wins; an `open` or unsanctioned task adds nothing.
- [ ] `next_due_includes_settled_flush` (`tests/wake_deferred.rs`): after a turn settles with
  a deferred wake pending, `next_due` ≤ settle time + `SETTLED_FLUSH`; after `tick` it is
  back to `wake_due_at`.
- [ ] `cycle_once_respects_cap` (`tests/github_poller.rs`): with more work than `cap`, the
  stub sees exactly `cap` requests, `deferred > 0`; `cycle_once(0)` sends nothing.
- [ ] `cycle_once_reports_rate`: stub answers `x-ratelimit-remaining: 0` with a reset:
  `remaining == Some(0)`, `retry_at == Some(reset)`; after a `502`, `retry_at` is the
  backoff's end; a healthy cycle reports `retry_at == None`.
- [ ] `tick_once_runs_every_loop` (`tests/wake_router.rs` or the handoff test file): one
  call expires a lapsed reservation, advances a due handoff and runs an autonomy pass.
- [ ] Every existing `github_*`, `wake_*`, `handoff_service`, `autonomy_*` test passes
  unchanged (the binary's loops are untouched).
- [ ] Archive: Postgres `max_of`, `SeqShift`, plain-path shift in both backends.
- [ ] `merge_offsets_clear_other_scopes` (pg_scope_matrix,
  `tests/store_isolation/archive.rs`): A sends more mail than B; export B, merge it back into
  B: no 23505, `message_seq_offset` ≥ A's max `seq`, B's agents' unread counts unchanged, A
  unchanged.
- [ ] `plain_import_clears_other_scopes` (pg_scope_matrix): A holds mail; export A, import
  plain into an empty scope (create `c` from the test's storage, or reuse B before it is
  seeded): `Imported`, every imported `seq` > A's max, cursors' unread counts equal the
  source's, a new message in the target then gets a fresh `seq`. Make the existing
  `scope_isolation_archive` import assert `Ok` instead of `let _ =`.
- [ ] `store_archive` and `store_archive_merge` pass unchanged (shift 0 with one scope). If
  a `require_empty: false` conflict test relied on a `seq` collision, make it collide on an
  id instead and say so in the PR.
- [ ] Offboarding: `Storage` methods, `TableScopes`, `ScopeBackend` methods, the two
  `StoreError` variants, `PURGE_ORDER`/`PURGE_SELF_REFS`, `key_scope` and `use_token` state
  checks, both backends; the migration pair.
- [ ] Harness: `pg_two_scopes_storage() -> (Arc<dyn Storage>, ScopeInfo, ScopeInfo,
  TestSchema)` (as `APP_ROLE`), `pg_two_scopes` built on it, and
  `pg_storage_matrix!(name, |storage, a: ScopeInfo, b: ScopeInfo| …)`.
- [ ] `last_active_scope_cannot_be_disabled` (backend_matrix, `tests/store_scope.rs`):
  `disable_scope(default)` is `LastActiveScope` on both backends; nothing changed.
- [ ] `purge_refuses_active_scope` (backend_matrix): `ScopeActive`; an unknown id is `done`;
  `enable_scope` on the active scope is `Ok`; `disabled_scope` is `None`.
- [ ] `disabled_scope_resolves_nothing` (pg_storage_matrix, `tests/store_isolation/
  offboard.rs`): B holds a token (granted B only), a token granted A and B, a pending
  enrollment and a hook. After `disable_scope(b)`: `scope(b)` and `scope_of_key` for each
  of B's keys are `None`; `token_scopes` of the shared token lists only A; `use_token` on a
  handle to B taken before the disable is `None`; A resolves and authenticates as before.
  After `enable_scope(b)` every answer is back.
- [ ] `concurrent_disables_leave_one_active` (pg_storage_matrix): `disable_scope(a)` and
  `disable_scope(b)` raced: one `Ok`, one `LastActiveScope`, one scope active.
- [ ] `purge_scope_empties_every_table` (pg_storage_matrix): seed B through `World`-style
  services (tasks with parent, origin and waiting links, messages with `reply_to`, a merged
  agent and project, a PR with a pending merge, usage, limits, a handoff, settings); seed A
  the same. Disable B; call `purge_scope(b, 7, now)` until `done`, asserting each call's
  `deleted` ≤ 7 and that it makes progress. Then (admin pool) no table in `PURGE_ORDER` has
  a row with B's `scope_id`, no `scope_keys`/`token_grants` row names B, the `scopes` row is
  gone, the B-only token is revoked, the A+B token still authenticates in A and its
  `scope_of_key` is A; A's `archive_export` is identical before and after.
- [ ] `purge_order_matches_catalogue` (pg-tests, `tests/pg_rls.rs`): `PURGE_ORDER` is
  exactly the scoped tables, and for every FK between two of them the child comes first,
  except the pairs in `PURGE_SELF_REFS`, which name every self-reference.
- [ ] `every_scoped_table_has_scope_index` (pg-tests, `tests/pg_rls.rs`): every scoped table
  has an index whose first column is `scope_id`.
- [ ] `sqlite_sql_mentions_scope_id` and `every_table_scoped_or_listed` pass (new SQLite
  statements on `scopes` carry `/* unscoped: the scopes */`).
- [ ] Docs: `docs/architecture.md` scoping section gains "Extension points" (credentials,
  `tick_once`/`next_due`/`cycle_once`, archive offsets, disable → export via
  `disabled_scope` → purge, stale handles); `docs/delivery.md` notes the provider seam;
  AGENTS.md index rule. No `configuration.md`/`cli.md` change: the binary gains no flag.

**Size.** ~27 files, ~2.1k lines: src ~800 (credentials/AppState/poller ~200, wake ~150,
archive ~100, offboarding ~350), migration ~60, tests ~1.1k, docs ~80.

#### Open decisions (owner)

1. **`with_github` shape.** A: the spec's `(read, Option<merge>)`, wrapped in `ByPurpose`
   for the merger. B: one purpose-aware `Arc<dyn GithubCredentials>` (the trait already takes
   a purpose). *Recommendation: A.* Whether **Merge PR** is offered must be known without an
   async per-repo call; with B it would always be offered.
2. **What `next_due` covers.** A: timers only (receiver leases, reservations, task leases,
   settled flush), caller ticks at least every `TICK`. B: also `now` whenever queued tasks or
   deferred wakes exist. *Recommendation: A.* With B a scope whose queued task has no free
   session is due on every call (busy loop); the binary already retries those every `TICK`.
3. **Disable semantics.** A: state flip only, reversible; resolution stops through state
   checks (`scope`, `scope_of_key`, `token_scopes`, `use_token`); keys, grants and tokens
   are cleaned at purge, and only tokens left with no grant are revoked. B: the spec's
   delete keys and revoke tokens at disable. *Recommendation: A.* Tokens are server-level
   since PR 3: B would kill tokens granted to scopes that stay active, and `enable_scope`
   could not undo it.
4. **Purge on SQLite.** A: refusals only (one scope is always the last active). B: port the
   purge SQL anyway. *Recommendation: A;* the SQLite purge would be unreachable code.
5. **Purge indexes.** A: the migration above (22 `(scope_id)` indexes + 1 partial). B: no
   migration; purge deletes child rows through their parents' ids. *Recommendation: A.* B
   still leaves every parent delete's RI lookup scanning shared tables on the 26 unindexed
   child columns, and 22 tables without a `scope_id` index are a cost for any per-scope scan.
   The price is one more index per write on those tables.
6. **One PR or two.** A: one PR. B: 6a `feat(store): per-scope credentials, scheduling and
   archive offsets` (no migration, ~1.1k lines) then 6b `feat(store): disable, enable and
   purge scopes` (migration, ~1k). *Recommendation: B;* 6a closes the archive gap and has no
   migration, so it can merge while 6b's purge is reviewed. Both stack on main after #179.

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
