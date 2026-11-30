# Scoped storage and PostgreSQL row-level security

Status: approved (Axle task `axl-8f5a9b14`). Plan:
[`docs/superpowers/plans/2026-11-30-scoped-storage.md`](../plans/2026-11-30-scoped-storage.md).

## 1. Intent

A single Axle database can hold data for more than one **scope**. Scopes never see each
other's data. Each stored row belongs to exactly one scope, and every store operation runs in
exactly one scope. On PostgreSQL the database enforces the boundary as well (forced
row-level security that fails closed), so a missing filter in Rust cannot leak rows.

The `axl` binary serves **one scope**. Its behaviour does not change: no setting, MCP tool or
UI page changes, and the only `/v1` additions are the scope check and `GET /v1/scopes`
(§2.2), which with one scope accept every request they accepted before. Serving several scopes from one process is for programs that
embed the `axle` library. This spec defines what the library guarantees and the interfaces an
embedder builds on. How an embedder routes requests, signs users in, stores credentials,
schedules work and offboards a scope is the embedder's to implement.

### Goals

- A `ScopeId` that is part of the store's identity: a store handle is bound to one scope and
  cannot run a query outside it.
- A `scopes` table in which every scope has a real id (UUIDv7). A database gets its first
  scope, `default`, by migration, and existing rows are backfilled into it.
- A `scope_id` column on every table that holds data, with every natural-key uniqueness rule
  made per scope.
- SQLite: one scope only, with an explicit `scope_id` filter in every statement anyway.
- PostgreSQL: a transaction-local scope, `FORCE ROW LEVEL SECURITY` with policies that raise
  42501 when no scope is set, a migrations/runtime role split, and composite `(scope_id, id)`
  foreign keys.
- A Postgres isolation suite that proves no store area leaks across scopes.
- Extension points (§6) for per-scope credentials, scheduling, archive and offboarding.

### Non-goals

- Serving several scopes from the `axl` binary, per-scope sign-in, per-scope GitHub
  credential storage, a scheduler policy for many scopes, offboarding policy, and operations
  across all scopes. An embedder implements these on the interfaces in §6.
- Public names other than "scope".

**Naming caution.** `scope` already means something else in three places:
`settings.scope` and `setting_events.scope` (`user` or a project id, `SettingScope` in
`src/settings.rs`), `github_health.scope` (`token` or a project id), and
`Event::DeliveryHealthChanged { scope }`. So the new column is always `scope_id`, the type is
always `ScopeId`, and the PostgreSQL setting is `axl.scope_id`.

## 2. How a store operation gets its scope

Today `open_store` returns one `Arc<dyn Store>`, and `AppState::new` (`src/http/mod.rs`)
hands it to every service, the event bus, the wake router and the GitHub client. The `Store`
trait has **143 methods**, each with a body in both backends, a delegate in each `mod.rs` and
a wrapper in `tests/common/pausing_store.rs`.

### 2.1 Scope-bound handles and `Storage`

The backend structs carry their scope. A small `Storage` trait owns the pool and hands out
bound handles:

```rust
// src/domain.rs, like the other ids
pub struct ScopeId(Uuid); // UUIDv7

pub struct ScopeInfo { pub id: ScopeId, pub name: String, pub state: ScopeState,
                       pub created_at: OffsetDateTime }
pub enum ScopeState { Active, Disabled }

// src/store/mod.rs
#[async_trait]
pub trait Storage: Send + Sync {
    /// A `Store` whose every operation runs in `scope`. `None` if it does not exist or is
    /// not active.
    async fn scope(&self, scope: ScopeId) -> StoreResult<Option<Arc<dyn Store>>>;
    async fn scope_by_name(&self, name: &str) -> StoreResult<Option<ScopeInfo>>;
    /// Refused on SQLite when a scope already exists (§4), and on PostgreSQL when the
    /// runtime role bypasses RLS (§5.3).
    async fn create_scope(&self, name: &str, now: OffsetDateTime) -> StoreResult<ScopeInfo>;
    /// Keyset-paged, ordered by id.
    async fn list_scopes(&self, after: Option<ScopeId>, limit: u32) -> StoreResult<Vec<ScopeInfo>>;
    /// A token, enrollment or hook hash to its scope (§2.2): the only cross-scope read.
    async fn scope_of_key(&self, kind: ScopeKeyKind, hash: &str) -> StoreResult<Option<ScopeId>>;
    /// Whether the PostgreSQL runtime role bypasses RLS (§5.3); always `Enforced` on SQLite.
    async fn isolation(&self) -> StoreResult<Isolation>;
}
pub async fn open_storage(backend: &Backend) -> StoreResult<Arc<dyn Storage>>;
/// Unchanged signature: the store of the only scope. Errors when there are several.
pub async fn open_store(backend: &Backend) -> StoreResult<Arc<dyn Store>>;
```

`SqliteStore` and `PostgresStore` become `{ db: ScopedPool, scope: ScopeId }`. `ScopedPool`
wraps the pool and does **not** expose it. Its only methods are `read()` and `write()`, which
return a transaction already bound to the scope (§4, §5). A query that skips the scope does
not compile. The 78 Postgres reads that run on `&self.pool` today move onto `read()`.

The `Store` trait, the services, MCP, `/v1`, the UI and the existing tests stay as they are.
An embedder builds one `AppState` per scope over `storage.scope(id)`, so each scope has its
own services and `EventBus`, and SSE is isolated by construction.

Two alternatives were rejected. A `scope` parameter on all 143 methods gives 143 chances to
pass the wrong scope. A task-local scope is dropped silently by every `tokio::spawn`.

### 2.2 Pre-scope lookups

A few unauthenticated inputs must map to a scope before any scoped query runs: the bearer
token hash, an enrollment's code hash and user-code hash, and later the deploy hook id
(`delivery_hooks.hook_id`). They go into an **unscoped** table, `scope_keys (kind, hash,
scope_id)`, primary key `(kind, hash)`, written in the same transaction as the token,
enrollment or hook. It holds hashes only, the same values the scoped tables hold. The `axl`
binary never calls `scope_of_key`; an embedder's router does.

**Tokens and grants.** A token is user-level, one per server, and carries a set of
**granted scopes**, like an OAuth grant. Each request names its scope in `X-Axl-Scope` (by
name or id). The server accepts the request only when the token grants that scope, and
refuses it otherwise with 403 `scope_not_granted`. A token with a single grant needs no
header; a token with several and no header is refused with 403 `scope_required`.
`GET /v1/scopes` lists the caller's grants as `{id, name}`. The check is one function
(`http::scope::granted_scopes` feeding `check_scope`), run by the bearer-token middleware
on every `/mcp` and `/v1` request.

Staging: PR 7 ships the header, the check and the route with one implicit grant per token,
the server's single `default` scope. PR 3 adds the grants table (unscoped, like
`scope_keys`; every existing token is granted the `default` scope by migration) and swaps
it in behind `granted_scopes`, so enforcement against real grants lands there, with its
test `one_token_many_granted_scopes`.

### 2.3 CLI: switching between servers

The CLI can hold several servers and switch between them. `ClientConfig` gains a table of
named servers and a current one:

```toml
current = "work"
[servers.work]
url = "https://axl.example.com"
[servers.home]
url = "http://127.0.0.1:7420"
```

`axl server list`, `axl server add <name> <url>`, `axl server use <name>`, and `--server
<name>` for one command. The existing top-level `server_url` stays as the server named
`default`, so current configs keep working: a config with only `server_url` loads as one
server with its single scope. Each named server has its own token file,
`~/.axl/tokens/<name>` (one user-level token per server, §2.2); `default` keeps
`~/.axl/token`.

Scopes are chosen per request, not per token: `axl scope list` (from `GET /v1/scopes`),
`axl scope use <name>` (stored as the server's `scope`), `axl scope bind <name>` (pins the
current repository to the server and scope in the machine-local `~/.axl/projects.toml`), and
`--scope <name>` for one command. The scope is `--scope`, then the repository binding, then
the server's stored scope; the server is `--server`, then the binding, then `current`. The
bridge resolves both at start, sends `X-Axl-Scope` on every request, and records them in
its session file, so the hooks send the same scope with the same server's token.

## 3. Schema

### 3.1 New tables (unscoped, no RLS)

| Table | Columns | Purpose |
|---|---|---|
| `scopes` | `id` PK (UUIDv7), `name` UNIQUE, `state` (`active`/`disabled`), `created_at`, `disabled_at` | Every scope. |
| `scope_keys` | `kind`, `hash`, `scope_id`; PK `(kind, hash)` | Pre-scope lookups (§2.2). |

### 3.2 Tables that get `scope_id` (NOT NULL)

All 37 tables the migrations create today:

`projects`, `project_aliases`, `tokens`, `host_aliases`, `enrollments`, `agents`,
`sessions`, `session_tools`, `agent_cursors`, `tasks`, `task_projects`, `task_events`,
`task_links`, `task_workspaces`, `task_prs`, `task_stages`, `review_findings`, `messages`,
`message_recipients`, `outbox`, `usage_records`, `usage_allocations`, `project_delivery`,
`delivery_signals`, `delivery_versions`, `delivery_hooks`, `github_cache`, `github_health`,
`project_wake_settings`, `runners`, `wake_attempts`, `server_settings`, `settings`,
`setting_events`, `delegations`, `stall_dismissals`, `file_reservations`.

Child tables get the column too: RLS needs it on the row itself, and the composite foreign
keys (§5.4) need it.

Unscoped: `scopes`, `scope_keys`, `_sqlx_migrations`, `sqlite_sequence`, and the SQLite
FTS5 table `messages_fts` with its shadow tables. `messages_fts` is keyed by `messages.seq`,
so a search always joins `messages` and filters on `messages.scope_id`.

### 3.3 Uniqueness rules

**Rule:** a unique key made only of natural values (text, numbers) leads with `scope_id`. A
key that contains a scoped row's UUID is already scope-safe.

| Constraint today | Becomes | SQLite |
|---|---|---|
| `projects.key UNIQUE` | `UNIQUE (scope_id, key)` | table rebuild |
| `projects_local_folder (local_host, local_folder)` | `(scope_id, local_host, local_folder)` | index |
| `task_prs_repo_number (repo, number)`, `task_prs_url (url)` | lead with `scope_id` (two scopes may track one PR) | index |
| `usage_dedupe (harness, dedupe_key)` | `(scope_id, harness, dedupe_key)` (a global key would be an "already ingested" oracle) | index |
| `settings` PK `(scope, key)` | PK `(scope_id, scope, key)` | rebuild |
| `github_cache` PK `key` | PK `(scope_id, key)` (scope A's ETag must not answer B's 304) | rebuild |
| `github_health` PK `scope` | PK `(scope_id, scope)` | rebuild |
| `server_settings` PK `id CHECK (id = 1)` | PK `scope_id` (one row per scope) | rebuild |
| `project_aliases_key`, `_folder` (not unique) | lead with `scope_id` | index |

These stay global on purpose: `tokens.hash`, `enrollments.secret_hash` and `user_code_hash`,
`delivery_hooks.hook_id` (all random and mirrored in `scope_keys`), and the identity
sequences `messages.seq`, `outbox.seq` and `setting_events.seq`. Those are monotonic within a
scope as well, which is all cursors need (§6.3 covers import).

The 27 Postgres `ON CONFLICT` targets and their SQLite twins name the new keys, for example
`projects.rs:291` becomes `ON CONFLICT (scope_id, key)`. Whole-table scans (`list_projects`,
`list_tokens`, `delivery_in_flight`, `list_queued`, `list_pending_enrollments`,
`open_delegations`, `stall_dismissals`) get an index that leads with `scope_id`.

### 3.4 Migrations

Each follows AGENTS.md: `YYYYMMDDHHMM_name.sql`, stamped in UTC when the PR is written, the
same name in both directories, and stamped after every migration on `main`.

1. `<stamp>_scopes.sql`: creates `scopes` and `scope_keys` and inserts the `default` scope.
   Its id is a UUIDv7 built in SQL from the clock and random bytes (Postgres: `uuid_send`
   with the version bits set; SQLite: `strftime` and `randomblob`), because migrations run
   before any Rust code and the same step serves fresh and existing databases. Backfills
   `scope_keys` from `tokens.hash`, `enrollments.secret_hash`, `user_code_hash` and
   `delivery_hooks.hook_id`.
2. `<stamp>_scope_columns.sql`: adds `scope_id` to every §3.2 table and rewrites the §3.3
   keys.
   - **Postgres:** a `DO` block reads the default scope's id and runs, per table,
     `EXECUTE format('ALTER TABLE %I ADD COLUMN scope_id uuid NOT NULL DEFAULT %L', t, id)`.
     The default is a constant, so this is metadata-only on PG 11+ (no rewrite), and old rows
     read as the default scope. Then `ALTER COLUMN scope_id SET DEFAULT axl_current_scope()`
     (§5.2), so later inserts take the transaction's scope or fail.
   - **SQLite:** `-- no-transaction`, with the rebuild procedure `0002_plan_gate.sql` and
     `0010_wake_up.sql` use (`PRAGMA foreign_keys = OFF`, rebuild the five tables,
     `PRAGMA foreign_key_check`, `PRAGMA foreign_keys = ON`). Other tables get `ADD COLUMN
     scope_id TEXT NOT NULL DEFAULT ''` and `UPDATE … SET scope_id = (SELECT id FROM
     scopes)`. Each table gets two triggers: `BEFORE INSERT … WHEN NEW.scope_id = ''`
     aborts, and `BEFORE UPDATE OF scope_id` aborts.
3. `<stamp>_scope_rls.sql`: Postgres RLS and policies (§5.2). The SQLite file is a comment.
4. Four Postgres files for the composite foreign keys (§5.4). The SQLite files are comments.

## 4. SQLite: one scope, explicit filters

SQLite holds one scope. `Storage::create_scope` on SQLite returns a new
`StoreError::SingleScope` ("SQLite holds one scope; use PostgreSQL for several") whenever a
scope exists. The `scope_id` column exists so an archive moves between backends with its ids.

Every SQLite statement still filters on the scope, so a later change to several scopes cannot
leak:

- **Convention:** the scope is always bound as `?1`. `read()` and `write()` return a
  `ScopedConn` whose `query*` helpers bind `?1` before the caller's binds.
- **Every table reference is filtered,** joined children and lookups by UUID included
  (`WHERE id = ?2 AND scope_id = ?1`).
- **Inserts** bind `scope_id = ?1`. One that forgets is aborted by the trigger.
- **Helpers:** the column macros in `sqlite/common.rs` (`task_cols!`, `pr_cols!`,
  `session_cols!`, `pending_messages!`, …) carry scoped `FROM`/`JOIN` fragments.
- **Lint** (`tests/store_scope.rs`): every string literal in `src/store/sqlite/*.rs` that
  names a scoped table after `FROM`, `JOIN`, `UPDATE`, `INTO` or `DELETE FROM` must mention
  `scope_id`, or carry `/* unscoped: <reason> */`. The same file checks that every migrated
  table has `scope_id` and both triggers, or is on the §3.2 unscoped list.

With one scope, a caller-supplied id always belongs to that scope, so SQLite needs no
resolve-before-reference rule.

## 5. PostgreSQL: transaction-local scope and forced RLS

### 5.1 Every query runs in a transaction that has set the scope

`SET LOCAL` cannot take bind parameters, so the bound transaction starts with
`SELECT set_config('axl.scope_id', $1, true)` (`true`: transaction-local, so a pooled
connection never carries a scope into its next checkout).

- `common::begin` (which already takes `MERGE_LOCK` shared) sets the scope first.
- A new `common::read` does the same for reads, using sqlx's `begin_with` with one
  simple-protocol batch, `BEGIN; SELECT set_config('axl.scope_id', '<uuid>', true)`, to save
  round trips. The UUID is formatted from the typed `ScopeId`, never from caller text.
- Session-level `SET` is never used. Transaction-local settings also work behind PgBouncer in
  transaction mode.

### 5.2 Policies that fail closed

```sql
CREATE FUNCTION axl_current_scope() RETURNS uuid LANGUAGE plpgsql STABLE AS $$
DECLARE v text := current_setting('axl.scope_id', true);
BEGIN
  IF v IS NULL OR v = '' THEN          -- '' : a session that set it in an earlier txn
    RAISE EXCEPTION 'axl.scope_id is not set' USING ERRCODE = '42501';
  END IF;
  RETURN v::uuid;
END $$;

-- for every table in §3.2:
ALTER TABLE tasks ENABLE ROW LEVEL SECURITY;
ALTER TABLE tasks FORCE ROW LEVEL SECURITY;      -- the table owner is subject too
CREATE POLICY axl_scope ON tasks
  USING (scope_id = axl_current_scope())
  WITH CHECK (scope_id = axl_current_scope());
```

- With no scope set, any statement on a scoped table raises 42501, and so does the
  `scope_id` default on insert. A missing scope is a bug, and an error finds it; zero rows
  would hide it.
- `WITH CHECK` rejects writing into another scope, even with an explicit `scope_id`, and an
  `UPDATE` cannot move a row.
- The Postgres SQL gains explicit `scope_id` filters only where they help the planner.

### 5.3 Roles

- **Superusers and `BYPASSRLS` roles ignore RLS, even when forced.** `FORCE` only stops the
  table owner from bypassing.
- **`AXL_MIGRATE_DATABASE_URL`** (optional): an owner role used only for migrations and the
  grants after them. Runtime always connects with `DATABASE_URL`, which should be a
  `NOSUPERUSER NOBYPASSRLS` role. With the split, the runtime role is a non-owner with
  `SELECT, INSERT, UPDATE, DELETE` and sequence usage, so it cannot disable RLS or drop a
  policy. The server issues the grants after migrating, never in a migration, because role
  names vary per deployment. Without the split, one non-superuser owner role still works.
- **Startup check:** `SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname =
  current_user`, reported by `Storage::isolation()`. With more than one active scope and a
  bypassing role, `open_storage` refuses and names the role and the fix. With one scope (the
  `axl` binary) it warns. `create_scope` refuses a second scope under a bypassing role.
- **Advisory locks** `TASK_LOCK` and `MERGE_LOCK` are keyed per scope with the two-key form,
  `pg_advisory_xact_lock(<const>, hashtext(scope))`, so unrelated scopes do not serialise.

### 5.4 Composite foreign keys

Foreign-key checks bypass RLS, so a single-column FK would accept another scope's UUID and
turn success or failure into an existence oracle. Every scoped FK becomes `(scope_id, x)
REFERENCES parent (scope_id, id)`.

| Parent (`UNIQUE (scope_id, id)`) | Child columns |
|---|---|
| `projects` | `projects.merged_into`, `.project_id` on `agents`, `agent_cursors`, `delegations`, `delivery_hooks`, `delivery_signals`, `delivery_versions`, `messages`, `outbox`, `project_aliases`, `project_delivery`, `project_wake_settings`, `task_projects`, `task_prs`, `tasks`, `usage_records` |
| `agents` | `agents.merged_into`, `agent_cursors.agent_id`, `delegations.agent_id`, `file_reservations.agent_id`, `message_recipients.recipient_agent_id`, `messages.from_agent_id`, `sessions.agent_id`, `task_events.actor_agent_id`, `tasks.created_by_agent_id`, `tasks.owner_agent_id`, `usage_records.agent_id`, `wake_attempts.from_agent_id` |
| `sessions` | `delegations.session_id`, `message_recipients.acked_by_session_id`, `.recipient_session_id`, `messages.from_session_id`, `session_tools.session_id`, `task_events.actor_session_id`, `task_workspaces.pin_session`, `tasks.created_by_session_id`, `tasks.owner_session_id`, `usage_records.session_id`, `wake_attempts.session_id` |
| `tasks` | `tasks.parent_id`, `.waiting_task_id`, `.origin_task_id`, `.task_id` on `delegations`, `file_reservations`, `messages`, `review_findings`, `task_events`, `task_links` (and `.target_id`), `task_projects`, `task_prs`, `task_stages`, `task_workspaces`, `usage_allocations`, `wake_attempts` |
| `tokens` | `tokens.replaced_by`, `.token_id` on `enrollments`, `host_aliases`, `messages`, `sessions`, `task_events`, `tasks`, `usage_records` |
| `messages` | `message_recipients.message_id`, `messages.reply_to` |
| `runners` | `wake_attempts.runner_id` |
| `usage_records` | `usage_allocations.usage_id` |

That is 8 parents and 67 FKs. None has an `ON DELETE` action today; nullable columns keep
`MATCH SIMPLE`, so a NULL child is not checked. Any future `ON DELETE SET NULL` must name the
column (`SET NULL (x)`, PG 15+), or it would null `scope_id` too.

The migration avoids long locks, in four files that run in order:

1. `_scope_fk_index.sql` (`-- no-transaction`): `CREATE UNIQUE INDEX CONCURRENTLY
   … (scope_id, id)` on the 8 parents. No write lock.
2. `_scope_fk_add.sql`: `SET LOCAL lock_timeout = '5s'`; `ADD CONSTRAINT … UNIQUE USING
   INDEX` on each parent, then each new FK `NOT VALID`. Brief locks; only new rows are
   checked. If a lock is not granted in 5 s, the migration rolls back and the next start
   retries, instead of queueing behind traffic.
3. `_scope_fk_validate.sql`: `VALIDATE CONSTRAINT` for each FK. It takes `SHARE UPDATE
   EXCLUSIVE` on the child and `ROW SHARE` on the parent, so reads and writes continue.
4. `_scope_fk_drop.sql`: drops the old single-column FKs (brief lock, `lock_timeout`).

## 6. Extension points for embedders

The library provides these interfaces. Policy on top of them (limits, retention, schedules,
who may call what) is the embedder's.

### 6.1 Per-scope credentials

The existing `GithubCredentials` seam (`src/delivery/github/credentials.rs`) is the only way
code reaches a GitHub token. `AppState` gains a builder that takes the provider for its
scope; the `axl` binary keeps passing `StaticToken` from `AXL_GITHUB_TOKEN` and
`AXL_GITHUB_MERGE_TOKEN`.

```rust
impl AppState {
    pub fn with_github(self, read: Arc<dyn GithubCredentials>,
                       merge: Option<Arc<dyn GithubCredentials>>) -> Self;
}
```

### 6.2 Scheduling

The binary's two loops (the wake ticker every `TICK`, the GitHub poller every
`AXL_GITHUB_POLL_SECS`) stay as they are for its one scope. Each loop body is callable once,
so an embedder can drive many scopes from its own scheduler without a task per scope:

```rust
impl WakeService {
    pub async fn tick(&self) -> StoreResult<()>;                   // exists today
    pub async fn next_due(&self) -> StoreResult<Option<OffsetDateTime>>;
}
impl Poller {
    /// One cycle under `cap` requests. Reports what it spent and when the token may next
    /// be used, so a caller can share a budget across scopes.
    pub async fn cycle_once(&self, cap: u32) -> CycleReport;
}
pub struct CycleReport { pub requests: u32, pub remaining: Option<u32>,
                         pub retry_at: Option<OffsetDateTime> }
```

Leases expire inside the guarded claim SQL and stalls are computed on read, so neither needs
a loop.

### 6.3 Archive

Export and import already run through one store handle, so they work per scope. Rows do not
carry `scope_id`; the import sets it from the target handle, and the archive header records
the source scope's id and name. Two changes make imports between scopes safe:

- `ImportPlan` (with `merge: Option<MergeOptions>`) stays as today (`axl move` and `axl move
  --merge`), and runs in whichever scope's handle the caller opened. "Empty target"
  (`blocking_rows`) is counted in that scope.
- The merge offsets (`message_seq_offset`, `setting_seq_offset` in
  `src/store/archive/merge.rs`) must clear every scope's `seq`, but RLS hides other scopes'
  rows from `MAX(seq)`. `MergeDb::max_of` therefore reads the identity sequence's last value.
  A plain import into an empty scope uses the same offsets when other scopes hold rows.

An embedder that wants an archive of several scopes runs these per scope.

### 6.4 Offboarding

```rust
#[async_trait]
pub trait Storage {
    // … §2.1, plus:
    /// Disables `scope`: `scope()` returns `None`, its `scope_keys` rows are deleted (its
    /// tokens and enrollments stop resolving at once), and its tokens are revoked. Refused
    /// for the last active scope.
    async fn disable_scope(&self, scope: ScopeId, now: OffsetDateTime) -> StoreResult<()>;
    async fn enable_scope(&self, scope: ScopeId) -> StoreResult<()>;
    /// Deletes up to `batch` rows of a disabled scope, child tables first, each call its own
    /// short transaction. `done` once the `scopes` row is gone. Refused for an active scope.
    async fn purge_scope(&self, scope: ScopeId, batch: u32) -> StoreResult<PurgeProgress>;
}
```

An embedder decides when to export first, how long to wait before purging, and who may
call these. The `axl` binary does not call them.

### 6.5 Event bus

`EventBus` (`src/events.rs`) lives in the per-scope `AppState`, so outbox rows carry the
scope and `/v1/events` and `/ui/live` see only their own scope. A future LISTEN/NOTIFY relay
must carry `scope_id` and deliver only to that scope's bus.

`RateLimiter<TokenId>` keys by token id, unique across scopes. The login and enrollment
limits are per IP. UI sign-in in the `axl` binary stays the server owner's; per-user or
per-scope sign-in is an embedder's.

## 7. Testing

### 7.1 No twin runs

A "twin run" would run every store test a second time, in two scopes of one database, so a
leak shows up as a doubled list or a failed insert. It would roughly double store-test CI
time, and with SQLite holding one scope it could only run on Postgres, where RLS already
filters every table. Instead, §7.2 and §7.3 test isolation directly, and CI time stays flat.

### 7.2 Postgres isolation suite

`pg_scope_matrix!(name, |a, b| async move { … })` (`--features pg-tests`) gives a test two
scope handles in one fresh schema, connected as the non-superuser test role (§7.3). There is
one test per store area: `tasks`, `messages`, `delivery`, `github`, `wake`, `wake_queue`,
`workspace`, `settings`, `usage`, `links`, `done_ack`, `projects`, `agents`, `auth`,
`events`, `delegations`, `hosts`, `archive`, `reservations`. Each writes in scope A with the
same natural keys B will use, then asserts from B:

- every read is empty or `None`;
- every guarded write by A's ids affects nothing (`claim_task`, `transition_task`,
  `ack_messages`, `link_pr`, `release_delegation`, …);
- a reference to A's id is refused by the composite FK;
- A's rows are unchanged afterwards.

SQLite gets one test, that a second scope is refused, plus the §4 lint.

### 7.3 Fail-closed and role tests

- The harness creates `axl_test_app NOSUPERUSER NOBYPASSRLS` once, idempotently (it catches
  `duplicate_object`, because tests race), grants it each per-test schema, and has the pool
  run `SET ROLE axl_test_app` in `after_connect`. Otherwise every Postgres test runs as a
  superuser and proves nothing about RLS.
- Raw SQL as the app role without `axl.scope_id` set: `SELECT`, `INSERT`, `UPDATE` and
  `DELETE` on a scoped table each raise **42501**.
- Scope A set, `INSERT … scope_id = B`: rejected by `WITH CHECK`.
- Catalogue check: every scoped table has `relrowsecurity`, `relforcerowsecurity` and an
  `axl_scope` policy; unscoped tables have none; every scoped FK is composite.
- Startup: a superuser with two scopes is refused; with one, it warns.
- Offboarding: a disabled scope's token gets 401; `purge_scope` leaves no row in any §3.2
  table; the last active scope cannot be disabled.

## 8. Rollout

Each PR merges on its own and leaves the `axl` server working. PRs 2–6 touch `src/store/`,
so they merge **one at a time in this order**, each stacked on the one before. PR 7 touches
only the client and can merge at any point.

| # | PR | Contents | Store |
|---|---|---|---|
| 1 | `docs:` this spec and the plan | — | no |
| 2 | `refactor(store): scope-bound store handles` | `ScopeId`, `Storage`, `open_storage`, `ScopedPool`, Postgres reads through `read()`, per-scope advisory locks. | yes |
| 3 | `feat(store): scopes table, default scope and scope_id columns` | Migrations 1–2, per-scope keys, SQLite rebuilds, triggers, explicit filters and lint, the SQLite single-scope refusal. The hot spot: nothing with a migration stacks above it. | yes |
| 4 | `feat(store): forced row-level security on PostgreSQL` | Migration 3, `AXL_MIGRATE_DATABASE_URL` and grants, the startup role check, the test role, §7.2 and §7.3. | yes |
| 5 | `feat(store): composite scope foreign keys on PostgreSQL` | The four §5.4 migrations and the catalogue check. | yes |
| 6 | `feat(store): extension points for scoped embedders` | §6.1–§6.4: `with_github`, `next_due`, `cycle_once`, the `max_of` change, `disable_scope`, `enable_scope`, `purge_scope`. | yes |
| 7 | `feat(cli): switch between servers` | §2.3: `[servers]`, `axl server list/add/use`, `--server`. | no |

## 9. Risks

| Risk | Mitigation |
|---|---|
| RLS silently off (superuser or `BYPASSRLS` role) | Refusal with more than one scope; test role; `AXL_MIGRATE_DATABASE_URL` split |
| A SQLite statement without a filter | One scope only; insert trigger; §4 lint |
| FK checks bypass RLS | Composite `(scope_id, id)` FKs; isolation suite |
| Long locks while adding FKs | `CONCURRENTLY`, `NOT VALID` then `VALIDATE`, `lock_timeout` |
| Extra Postgres round trips on every read | Single-batch `begin_with`; benchmark in PR 2 |
| SQLite rebuild of `projects` (many FKs point at it) | The procedure from 0002 and 0010; `foreign_key_check`; migration test on a copy of a real database |
| Global `seq` collides on import | Offsets from the sequence's last value |
| `scope` already means a setting or health scope | Always `scope_id` / `ScopeId` / `axl.scope_id` |
| A table added later without `scope_id` | Table inventory and catalogue checks fail |

## 10. Decisions

1. **Scope-bound handles plus `Storage`** over a parameter on every method or a task-local
   scope (§2.1).
2. **Every scope has a UUIDv7 in `scopes`; no nil scope.** The first one is created by
   migration, so a fresh database and an upgraded one look the same.
3. **The `axl` binary serves one scope.** Serving several is for embedders. The CLI switches
   between servers, not scopes (§2.3).
4. **Postgres roles:** optional `AXL_MIGRATE_DATABASE_URL`; a bypassing runtime role is
   refused with more than one scope and warned about with one (§5.3).
5. **Fail closed by raising 42501** (§5.2).
6. **SQLite holds one scope, with explicit filters anyway** (§4). **Postgres gets composite
   FKs now**, while tables are small (§5.4).
7. **Credentials, scheduling, archive and offboarding** are interfaces in the library and
   policy in the embedder (§6).
8. **No twin runs;** a Postgres isolation suite and raw-SQL 42501 tests instead (§7).
9. **UI sign-in in the binary stays the server owner's.**
