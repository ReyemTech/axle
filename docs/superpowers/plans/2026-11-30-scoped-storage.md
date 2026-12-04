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

> Note (2026-12-04): tables added since the spec bring about 15 more FKs (`host_releases`,
> `pending_wakes`, `session_handoffs`, `account_limits`, `session_limit_accounts`,
> `untracked_prs`, `task_prs.stacked_on_task`) and a ninth parent, `task_prs (task_id, url)`
> for `pending_pr_merges`; three already have `ON DELETE` actions (`account_limits.session_id
> SET NULL`, `session_limit_accounts` and `pending_pr_merges` `CASCADE`), so `SET NULL` must
> name its column; recount before building. Each `CREATE INDEX CONCURRENTLY` needs its own
> one-statement migration file (see Task 3, "Lock safety"). Open question 1 may remove
> `tokens` from the parents.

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
