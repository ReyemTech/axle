# AGENTS.md

Guidance for coding agents (Claude Code, Codex, OpenCode) working in this repository.

Axle is a self-hosted Rust MCP server: coding agents on different machines and harnesses send
each other durable messages and claim tasks under renewable leases, with a live web UI for the
human owner. One crate (`axle-mcp`) builds one binary, `axl`, which is the server
(`axl serve`), the per-session stdio bridge (`axl bridge`), the harness hook (`axl hook`), and
the admin and onboarding CLI (`install`, `login`, `status`, `service`, `token`, `project`, …).
The workspace's second package, `crates/axl`, builds the same `src/main.rs` without the
`server` feature as the thin `axl-thin`, which forwards server commands to `axl-server`.

## Commands

```sh
just lint                                                       # fmt --check + the CI clippy line; run once, at the end
cargo fmt --check
cargo clippy --all-targets --features pg-tests -- -D warnings   # CI runs this exact line
AXL_TEST_PG_URL=postgres://postgres:x@localhost:5432/postgres cargo nextest run --features pg-tests   # full run
cargo test --doc                                                # doctests (nextest does not run them)
cargo check -p axl --all-targets                                # the thin axl (client half only)
cargo test -p axl                                               # its tests (forwarding to axl-server)
cargo test                                                      # fallback without nextest; SQLite backend only
AXL_TEST_PG_URL=postgres://postgres:x@localhost:5432/postgres cargo test --features pg-tests   # fallback, full
just ui-check         # the React UI (ui/): format, lint, types, vitest, duplication, build
just ui-e2e           # its Playwright specs (@csp, @axe, @popups) against a real axl serve
bash tests/helm.sh     # Helm chart: lint, render and assert every mode (needs helm)
bash tests/smoke.sh    # Docker image end to end (needs docker; AXL_SMOKE_IMAGE reuses an image)
AXL_BENCH_SCALE=1 cargo test --test misc bench_stats:: -- --ignored --nocapture   # stats read timings (default scale 0.1)
cargo test --release --test misc bench_ui:: -- --ignored --nocapture   # /ui/, board, needs, metrics: time and store calls by method
DATABASE_URL=sqlite://./axl.db cargo run -- serve   # local server on 127.0.0.1:7420, UI at /ui
```

Single test file / single test:

```sh
cargo nextest run --features pg-tests -E 'test(/^store_tasks::/)'                  # one file under tests/
cargo nextest run --features pg-tests -E 'test(/^store_tasks::lease_boundary/)'    # filter by name
cargo test --test store_work store_tasks::lease_boundary::sqlite   # fallback: one backend with cargo test
```

Integration tests build into a few area binaries, not one per file (`autotests = false`;
each binary costs seconds of fixed build time): `store`, `store_work`, `store_ship`,
`engine`, `delivery`, `server`, `wake`, `client`, `cli`, `misc` (`tests/areas/<area>.rs`)
and `ui` (`tests/ui/main.rs`). Each file `tests/<file>.rs` (or directory
`tests/<dir>/main.rs`) is a module of one of them, so its tests are named `<file>::…`. Pick
the area by what the file exercises; a new test file needs a `#[path = "../<file>.rs"] mod <file>;`
line in its area's root (`misc`'s `every_test_file_is_in_an_area` fails otherwise). Files
reach the shared helpers with `use crate::common;` (the area root declares `common` once,
with its macros) instead of `mod common;`. `scripts/ci/test-units.sh` lists which binary
holds which file.
`scripts/ci/test-times.sh <dir-or-junit.xml>…` sums a run's nextest JUnit (per binary,
unit, backend, the 30 slowest; `--max-total <s>` fails above a budget); fetch CI's with
`gh run download <run-id> -p 'junit-*' -D junit`.

nextest runs each test in its own process, four at a time (`[profile.default]` in
`.config/nextest.toml`); on an otherwise idle machine, `cargo nextest run -j 8` runs eight
at a time (keep the profile at four). CI runs the same suite with `--profile ci` in eight
shards. Under
nextest each slot's Postgres tests use their own database, `axl_nextest_<slot>`
(created on first use, kept; a role without `CREATEDB` keeps the configured one), because
the migrator's advisory lock is per database.

**No clippy while iterating.** Clippy over every target is slow and pegs the CPU. After each
edit, check with `cargo check --all-targets` (add `--features pg-tests` when you touched
pg-gated code) and run only the affected test file (`cargo nextest run -E 'test(/^<file>::/)'`). Run
`just lint` once, at the end of the task, before committing or pushing.

Before pushing code, run the full SQLite suite (`cargo test`, or the configured full
`cargo nextest run` command above) and `just lint` once. Run PostgreSQL store-matrix tests
when changing store behavior and a local PostgreSQL test URL is available. Run
`bash tests/helm.sh` for chart changes and `bash tests/smoke.sh` for container/runtime changes
when their prerequisites are available. CI remains the final authority for its full matrix;
do not repeat full-suite or clippy runs after every edit. See
`docs/superpowers/specs/2026-12-10-local-build-speed-design.md` for local build measurements.

**Waiting for other builds.** When several agents share a machine and you wait for a free
build slot, count builds with `pgrep -x cargo` (the exact process name), never
`pgrep -f "<pattern>"`: a `-f` pattern also matches your own waiting shell, so the loop never
ends. Cap each wait (about 9 minutes) and recheck, rather than looping forever.

Store tests are written once with `store_matrix!(name, |store| async move { … })`
(`tests/common/mod.rs`), which expands to `name::sqlite` (always) and `name::postgres` (only
with `--features pg-tests`, a fresh database per test). New store behaviour gets a
`store_matrix!` test, never a SQLite-only one.

Test stores come from template databases, so a test does not run the migrations itself.
`sqlite_store()` copies `<temp>/axle-test-template-<hash>.db`, `sqlite_pool()` loads it
into an in-memory pool (for fixtures that need the raw `SqlitePool`), and `pg_store()` creates a
database of its own `TEMPLATE axl_tmpl_<hash>`, binds it without a migration check
(`PostgresStore::from_migrated_pool`) and drops it `WITH (FORCE)` afterwards without waiting
for the server to finish; a role without `CREATEDB` falls back to a schema per test. Test
connections run with `synchronous_commit = off`. `<hash>` covers every migration's
version, checksum and SQL (`common::template_hash`), so a changed migration builds a new
template. Every copy shares the template's default scope id: a test that models another
server, needs distinct scope ids or exercises the migrations takes `sqlite_store_fresh()` /
`pg_store_fresh()`, which migrate from scratch, or `pg_bare_schema()` / `sqlite_file()`.
Old templates are not cleaned up; delete stale `axle-test-template-*` files or `axl_tmpl_*`
databases by hand.

Fake executables that tests spawn (`codex`, `curl`, shims) go through
`tests/common/fake_bin.rs` (`fake_bin(dir, name, body)`), never `fs::write` plus `chmod`:
running a script this process just wrote fails now and then on Linux with `ETXTBSY`. Put
per-test state next to the link (`$(dirname "$0")`), not in the body.

## Architecture (the parts that span files)

`docs/architecture.md` maps the tree; the load-bearing ideas:

- **Layers:** `src/http/` (axum router: probes, `/v1`, `/mcp`, `/ui`, bearer auth, rate
  limits) → `src/mcp/` (the 31 MCP tools on rmcp) and `src/ui/` → `src/service/` (business
  rules shared by MCP, `/v1` and the UI) → `src/store/` (`Store` trait with `sqlite/` and
  `postgres/` backends). Rules live in services and in the store's guarded SQL, not in handlers.
- **Files by area, so parallel work touches different files.** The store, its backends and
  the UI tests are split along the same areas (`tasks`, `messages`, `delivery`, `github`,
  `wake`, `wake_queue`, `workspace`, `settings`, `usage`, `links`, `done_ack`, `projects`,
  `agents`, `auth`, `events`):
  - `src/store/mod.rs` holds the one `Store` trait, `StoreError` and `open_store`; the
    request and outcome types and rules both backends share are in `src/store/<area>.rs`,
    re-exported from `store`, so callers keep writing `store::ClaimRequest`.
  - `src/store/{sqlite,postgres}/<area>.rs` hold that area's methods as inherent methods of
    `SqliteStore` / `PostgresStore`; `common.rs` holds helpers more than one area uses (row
    mappers, column macros, `live_*` guards, event recording, locks); `mod.rs` connects, runs
    migrations and has an `impl Store` that only delegates. A new store method is: the
    trait method in `mod.rs`, the shared types in `store/<area>.rs`, the body in each
    backend's `<area>.rs`, a one-line delegate in each backend's `mod.rs`, and a one-line
    timed delegate in `src/store/metered.rs` (plus `tests/common/pausing_store.rs`).
  - `tests/ui/main.rs` is the `ui` test binary (`cargo test --test ui`) with the test app and
    shared helpers; each area is a module (`tests/ui/board.rs`, `tests/ui/tasks.rs`, …) that
    starts with `use super::*`. Add UI tests to the area's module, not to `main.rs`.
- **Client and server halves.** The `server` feature (default on) gates the server modules
  (`store`, `service`, `http`, `ui`, `mcp`, `delivery`, `events`, `embed`, `archive`, …;
  `src/lib.rs`). Client code (`bridge`, `hook`, `cli`, `client`, `install`, `usage`, …) never
  imports them: an item both halves need lives in `src/shared/`, and its old server module
  re-exports it so server paths stay. A new client→server import fails CI's `thin` job
  (`cargo check -p axl`). Code that only the full build may run is
  `#[cfg(feature = "server")]`, with a `cfg(not(...))` path for the thin build. The MCP tool
  list the bridge serves offline is `src/shared/catalog.json`; after changing a tool, run
  `AXL_BLESS=1 cargo test --test misc mcp_catalog::`.
- **Two stores, one behaviour.** Every store method exists in both backends with identical
  semantics. Guarded changes (claims, status transitions) are a single statement or
  transaction whose `WHERE` clause is the rule, so a race has exactly one winner. The current
  time is computed in Rust (`src/clock.rs`) and passed in, never `now()` in SQL.
- **Migrations** live in `migrations/sqlite/` and `migrations/postgres/`, the same versions in
  both. They are embedded and run at every start; never edit, rename or delete one that has
  shipped. See "Migration versions" below.
- **History is append-only:** task events and messages are never rewritten; an edit records
  the previous value. "Archive"/"ack" hides, it does not delete.
- **Event bus** (`src/events.rs`): after each commit an outbox row is written, then broadcast
  in process. `/v1/events` and the UI's `/ui/live` SSE stream consume it. Events are hints;
  durable state is always re-read from inboxes and tasks. On Postgres each replica relays
  every replica's outbox rows (`LISTEN/NOTIFY`), so the server runs as several replicas;
  SQLite stays one.
- **Identity is never a tool argument.** The bridge adds the token and `X-Axl-Host/Harness/
  Project/Session` headers; the server resolves project → agent → session. Peer-written text
  is returned framed as information, not instructions.
- **Bridge and hook** (`src/bridge/`, `src/hook/`) run on agent machines. Hooks are strictly
  fail-open: an Axle outage must never block a harness.
- **Install** (`src/install/`, `src/daemon/`) edits Claude Code, Codex and OpenCode configs
  with timestamped backups and an install manifest, and writes launchd/systemd user units.
- **Web UI** is moving from server-rendered askama templates (`templates/`, htmx, vendored in
  `static/`) to a React app in `ui/` (TypeScript strict, Vite, Tailwind 4, shadcn/ui
  components on Base UI), a client of the operator API. Both are embedded in the binary.
  Node is needed only at build time (`npm ci && npm run build` in `ui/`); `cargo build` works
  without it. No CDN: every script, style, font and image is served by the binary. Strict CSP
  is unchanged (`script-src 'self'; style-src 'self'`): no inline script, no `eval`, no
  nonce, and no library that adds a `<style>` element at run time (Base UI runs under
  `CSPProvider disableStyleElements`). Design tokens live in `DESIGN.md` and
  `ui/src/styles/tokens.css`, kept equal by a test. Pages compose components from
  `ui/src/components/`; a page never imports a primitive library or calls `fetch` itself.
  All API access goes through the generated client in `ui/src/api/` (after an operator API
  change, `AXL_BLESS=1 cargo test --test misc http_openapi_snapshot::`, then `npm run
  api:gen` in `ui/`). No native widgets outside `ui/src/components/ui/`: no `<select>`,
  `<dialog>`, `<details>`, `window.confirm`/`alert`/`prompt`, native `title` tooltips, or
  `<input type=checkbox|radio|range|date|color|file>`; use the shadcn/Base UI primitives
  there, and text inputs, textareas and buttons only through its `Input`, `Textarea` and
  `Button` (ESLint enforces it). No token is stored where JavaScript can read it; every
  write carries `X-CSRF-Token`. If you touched `ui/`, run `just ui-check` once before
  committing (format, lint, types, tests with coverage, duplication, build). New pages are
  React; a classic page is changed only for fixes and keeps the vendored-library rule
  (`static/vendor.json`).

## Migration versions

sqlx 0.9 (`sqlx::migrate!`) takes a migration's version from the integer before the first `_`
in its file name; `0015_x.sql` is version 15. On every start it applies each pending migration
in ascending version order, including one whose version is lower than a version already
applied: it does not skip it and does not error. It errors when an applied file's checksum
changed. axl's own migrator (`store::migrate`) tolerates an applied version the binary does
not have (a rollback, or an old pod mid-rollout) unless its name marks it a contract or
rebuild step. `tests/migrations.rs` pins this behaviour.

- `0001`–`0015` are the historical sequential versions. Never rename them: a new name is a
  new version, and every deployed database would fail to start.
- Every new migration is named `YYYYMMDDHHMM_name.sql` (UTC, when you write it), with the
  same file name in `migrations/sqlite/` and `migrations/postgres/`. Two branches then never
  claim the same number.
- If two PRs merge in a different order than their timestamps, a database that already ran
  the later-stamped one applies the earlier-stamped one on its next start, after it. So a
  migration must not depend on another pending migration from a parallel branch; if it does,
  re-stamp it (rename the file) before it merges, never after.
- `cargo test --test store migrations::` fails if the two directories hold different versions or
  names, or if a migration after `0015` uses a short sequential number.
- A shipped migration that is too slow is fixed by a patched copy, never by editing it:
  `migrations/patched/<backend>/<same file name>` holds the copy, and
  `store::migrate::{POSTGRES,SQLITE}_PATCHES` runs it in place of the original under the
  original's checksum, so databases that applied the original still match and pending ones
  run the copy. A copy either only adds `ANALYZE` statements, or restructures queries and
  has a test that runs the original and the copy on the same seeded database and compares
  every row of the tables they write (listed in `EQUIVALENCE_TESTED`);
  `patched_migrations_only_add_analyze` checks it. Examples: `202612132230_delivery_merges`
  on Postgres (#429, `ANALYZE`: its new tables had no statistics when its `UPDATE` was
  planned) and on SQLite (an indexed temp table for the `auto_merged` lookup,
  `patched_delivery_merges_writes_identical_rows`).
- Migrations run through `store::migrate::run_logged` (progress lines on stderr). On
  Postgres a migrator takes sqlx's advisory lock with `pg_try_advisory_lock` and retries
  with backoff instead of queueing, and sets `client_connection_check_interval`, so a
  killed migrator's session ends instead of running on with the lock. On SQLite (whose sqlx
  lock is a no-op) it takes an OS lock on `<database>.migrate.lock`, so `axl token create`
  beside a migrating `axl serve` waits instead of racing it. Scripts wait on `/readyz`:
  `/healthz` answers before the database is migrated.
- **Expand and contract.** During a rollout the old axl still serves on the schema the new
  one migrated, so every release's migrations only expand it:
  - Additive changes ship first: new tables, nullable columns or columns with a `DEFAULT`,
    new indexes. Never a new `NOT NULL` column without a default, `SET NOT NULL`, or a
    column type change on a table an older release writes.
  - No rename in place: add the new column or table, write both, backfill, move the reads,
    and drop the old one as a contract step.
  - A drop (a contract step) ships at least one release after the release that removed its
    last reader and writer, so the release before it never touches what it drops. A unique
    index an `ON CONFLICT` names counts as a reader.
  - Backfills are idempotent (`WHERE` the target is still unset, `ON CONFLICT DO NOTHING`):
    a killed migration rolls back and runs again from the start.
  - `new_migrations_only_expand_unless_marked` in `tests/migrations.rs` refuses `DROP
    TABLE`, `DROP COLUMN`, `RENAME`, `ALTER COLUMN … TYPE`, `SET NOT NULL` and an `ADD
    COLUMN … NOT NULL` without `DEFAULT` in a new migration, unless the file carries
    `-- axl:contract <why>` (a contract step) or `-- axl:rebuild <why>` (a SQLite rebuild
    that keeps every column). Review checks the why; the rest of this list is review only.
  - A marked migration, and only a marked one, has `contract` or `rebuild` as a word in its
    file name (`202612200000_contract_drop_x.sql`); the same test checks the pairing. An
    older axl sees only that name (sqlx records it in `_sqlx_migrations`): it starts on a
    database with a newer additive migration, and refuses one with a newer contract or
    rebuild step (`store::migrate::is_breaking_name`).
  - The runtime `GRANT`s (`postgres/roles.rs`) run under the migration lock, after the
    migrations; the chart's `migrate` init container needs no pre-upgrade Job.
- Every data table has `scope_id NOT NULL` (see `docs/architecture.md`). A Postgres migration
  that writes rows into a scoped table must set the scope for each scope it writes, e.g. a
  loop over `scopes` running `set_config('axl.scope_id', id::text, true)`: the column
  default raises without it, and so does row-level security on the first row a read,
  update or delete reaches (a superuser migrating is not filtered, so do not rely on that).
  A SQLite migration names `scope_id` in every insert (the table's trigger aborts an empty
  one). A new scoped table,
  or a SQLite rebuild of one, carries `scope_id` and recreates both triggers
  (`<table>_scope_required`, `<table>_scope_fixed`); on Postgres it also enables and forces
  row-level security and adds the `axl_scope` policy, `USING (scope_id = (SELECT
  axl_current_scope())) WITH CHECK (scope_id = axl_current_scope())` (the subquery runs the
  function once per statement, not per row). `tests/store_scope.rs` and
  `tests/pg_rls.rs` fail otherwise. On Postgres a new scoped table also gets an index whose
  first column is `scope_id` (a purge and every per-scope scan go through it);
  `every_scoped_table_has_scope_index` and `purge_order_matches_catalogue` (add the table
  to `store::PURGE_ORDER`, children before parents) fail otherwise.
- On Postgres a new foreign key to a scoped table is composite, `(scope_id, col) → parent
  (scope_id, id)`, and the parent has a unique `(scope_id, id)` index; a `SET NULL` action
  names its column (`ON DELETE SET NULL (col)`), or it would null `scope_id` too. Validating
  one (`ADD` without `NOT VALID`, or `VALIDATE CONSTRAINT`) as an owner under forced
  row-level security checks only the bound scope's rows: do it as
  `202612050231_scope_fk_validate.sql` does. `catalogue_fks_are_composite` counts them.

## Rules

- UI work follows `DESIGN.md` (tokens, components, named rules) and `PRODUCT.md` (density is a
  feature; no glyph or colour carries meaning alone; light and dark themes).
- Conventional commits drive releases (release-plz, `release-plz.toml`): `feat`, `fix`,
  `perf`, `refactor`, `revert` or any `type!:` start a release; `docs`, `chore`, `ci`, `test`,
  `style` do not. The release PR writes `CHANGELOG.md`; don't hand-edit released sections.
- Report every PR opened for a task with `task_update { id, pr }`; each reported PR joins the
  task's stack. Close a superseded PR instead of relinking it. A PR based on another linked
  PR's head branch is stacked: while its parent is open, restack it with `gh stack rebase` or
  `git rebase --onto origin/<parent> <old-parent-tip>` and never rebase it onto `main`. After
  the parent merges, follow Axle's retarget and rebase note; squash or rebase merges may need a
  restack onto `main`, while a merge commit preserves the parent's commits. Follow the
  recommended order (the second task stacks) only on a same-code overlap (`severity: same_region`, or a "Same code
  as task …" thread note); a `paths` overlap (same files only) is worked in parallel. When
  `delivery.auto_restack` is on, Axle restacks a clean child itself (`shadow`, the default,
  only records): `git pull --rebase` before pushing again.
- Update the user docs under `docs/` (`mcp-tools.md`, `configuration.md`, `cli.md`,
  `web-ui.md`, …) in the same change as anything a user would notice.
- Larger changes get a design doc in `docs/superpowers/specs/` and a plan in
  `docs/superpowers/plans/` before they are built. `.superpowers/` (no `docs/`) is git-ignored
  scratch; never commit it.
- Releasing (tags, dist, Homebrew, crates.io, GHCR) is documented in `docs/releasing.md`.
