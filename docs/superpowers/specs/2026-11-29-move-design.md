# `axl move`: move all data between servers

Status: approved by the owner (task `01a2254d-cc0b-7422-b959-6442204d4579`), built in
`feat/axl-204d4579-move`. Implementation plan:
[`docs/superpowers/plans/2026-11-29-move.md`](../plans/2026-11-29-move.md).

## The approved design

`axl move` moves **all** Axle data from one server to another, in either direction:

- this machine's local server → a server URL;
- a server URL → this machine's local service;
- server URL → server URL.

It is a guided flow like `axl install`. It asks **From:** (1) this machine's local server or
(2) a server URL, then **To:** (1) a server URL or (2) this machine's local service. Scripts
use `axl move --from local|<url> --to <url>|local --yes`.

1. **Preflight.** Both servers answer `/readyz`, run the same Axle version, archive format and
   migration set, and accept the caller as the owner; the target is empty (defined below).
2. **Copy.** The source's `GET /v1/admin/export` is piped chunk by chunk into the target's
   `POST /v1/admin/import`. The CLI holds no more than a chunk; nothing touches disk.
3. **Verify.** The target checks its counts inside the import transaction, before COMMIT
   (every exported table holds what it held before plus the rows inserted, and the rows
   match the manifest), and returns those verified per-table counts. The CLI keeps a copy of
   the manifest line while it pipes the export and compares the manifest's counts with the
   returned ones. It does not re-count the live target, whose background work (the wake
   ticker expiring reservations, appending `wake_attempts`) may write as soon as the import
   commits. The CLI also says how many records the source gained during the copy (they stay
   on the source).
4. **Repoint.** "Point this machine at the new server?" On yes the CLI writes the target URL
   to `~/.axl/config.toml` and then runs what `axl install --server <url> --force` runs. The
   machine's token moved with the data, so install's whoami succeeds and it only reconfigures
   the harnesses: no new login. If the source was this machine's local service, the CLI offers
   to stop it (`--stop-source` for scripts).
5. **Rollback.** The CLI says plainly that the source is untouched and kept as a rollback, and
   that nothing was deleted.

## Server side

| Route | Auth | What |
|---|---|---|
| `GET /v1/admin/info` | owner | `axle_version`, `format_version`, `backend`, `migrations`, `counts`, `empty`, `blocking` |
| `GET /v1/admin/export` | owner | the archive, `application/x-ndjson`, streamed |
| `POST /v1/admin/import` | owner | loads an archive into an empty server, or refuses |
| `POST /v1/admin/grant/start` | none, per-IP limit | starts an owner grant request |
| `POST /v1/admin/grant/poll` | none, per-IP limit | returns the grant once approved |

Code: `src/http/admin.rs` (routes, owner middleware, grants), `src/archive/mod.rs` (format,
streaming writer and reader), `src/store/archive.rs` (the table decisions and shared rules),
`src/store/{sqlite,postgres}/archive.rs` (per-backend export and import), `src/ui/move_grant.rs`
and `templates/move_grant.html` (approval page), `src/cli/move_cmd.rs` (the flow).

Four store methods, in one block of the `Store` trait: `archive_schema`, `archive_counts`,
`archive_export(sink)`, `archive_import(plan, source)`. No migration was needed.

### Export

One read snapshot per export: SQLite opens a deferred transaction (its first read fixes the
WAL snapshot), Postgres `REPEATABLE READ, READ ONLY`. In that snapshot it reads the counts,
the applied migration versions and the highest outbox seq (the manifest), then streams every
exported table with `SELECT … ORDER BY <key>` row by row into a bounded channel the response
body reads. A client that goes away closes the channel and stops the export. A failure
mid-stream ends the body with an error, so the reader sees a broken archive (no `end` line),
never a short valid one.

### Import

One transaction on both backends (SQLite `BEGIN IMMEDIATE`, Postgres `BEGIN`):

0. **Serialise with every other write first**, so the emptiness check and the inserts are
   one atomic step. Postgres takes, in this order: the archive-import advisory lock (two-key
   form, its own class: `(0x61786c5f, 0x696d7074)`, "axl_impt"), so concurrent imports
   queue; `MERGE_LOCK` **exclusive**, which waits out and then blocks every write transaction
   (they all take it shared first); and `LOCK TABLE <every exported table>, outbox IN
   EXCLUSIVE MODE`, which also blocks single-statement writes that take no advisory lock
   while reads go on. SQLite's `BEGIN IMMEDIATE` holds the database's one write lock from the
   start. Either way a racing write lands before the import (which then refuses) or after it,
   and of two concurrent imports into one empty target exactly one commits; the other is
   refused as not empty. Tested on both backends (`concurrent_imports_one_wins`,
   `write_during_import_lands_after`).
1. With `require_empty` (always, over HTTP), count the exported tables inside the
   transaction, after those locks; any blocking rows → `NotEmpty`, nothing written (409
   `not_empty`).
2. For each row: the table must be exported and not come before the previous row's table in
   dependency order; unknown columns are refused; then **one plain `INSERT`**. No
   `ON CONFLICT`, no upsert, no skip. A unique or primary-key violation (a uuid, a natural key
   such as a project key or agent identity, a token hash) aborts the whole transaction with
   `ArchiveFault::Conflict { table, key, detail }` (409 `conflict`, e.g.
   `import refused: projects id=… conflicts with an existing row: …`). Any other failure
   (a missing reference, a bad value) is `ArchiveFault::Invalid` naming the table and key
   (400 `invalid_archive`).
3. Self-references (`projects.merged_into`, `agents.merged_into`, `tasks.parent_id`,
   `tasks.waiting_task_id`, `tasks.origin_task_id`) are inserted as NULL and set with an
   `UPDATE` once every row is in, so a row may point at one later in the archive (a subtask
   waiting on a newer task). Only these `(id, column, value)` triples are held in memory.
4. The archive reader checks the `end` line, that the row total matches it, and that every
   table's count matches the manifest, before it reports the end; a mismatch or a missing
   `end` fails inside the transaction.
5. Counters move past the imported maximum: Postgres `setval` on the identity sequences of
   `messages.seq` and `setting_events.seq` and on `outbox.seq` (to the larger of the source's
   highest outbox seq and the target's own); SQLite's AUTOINCREMENT counters follow explicit
   `seq` inserts by themselves, and `sqlite_sequence` for `outbox` is raised to the source's
   highest seq.
6. Re-count every exported table in the transaction: each must hold its earlier rows plus
   the rows inserted, or the import fails (`verify_counts`). Then commit. Ids, timestamps
   (microsecond precision) and history are preserved exactly. The reply carries the verified
   `imported` counts, the manifest's `manifest_counts` and `verified: "before_commit"`.

Postgres identity columns are `GENERATED ALWAYS`, so their inserts use
`OVERRIDING SYSTEM VALUE`. Every Postgres parameter carries an explicit cast
(`$1::uuid`, `::timestamptz`, `::int8`, `::jsonb`, …), so `integer` columns
(`delivery_signals.matched`, `server_settings.id`) take an `int8` by assignment.

The event bus is in-process: after an import the target publishes nothing about the imported
rows, and every reader (`/v1/events`, the UI's live stream) re-reads durable state.

### Owner auth

There was no owner credential for API routes: the admin secret exists only in the `secret`
and `trusted-header` UI modes, and a loopback local service usually runs with no sign-in.
Agent tokens are never accepted. Ruling: **accept the admin secret where one is configured,
and add the narrowest new credential, an owner grant**, approved through the same
type-the-code browser flow `axl login` uses:

- `POST /v1/admin/grant/start` returns a device code (kept by the CLI) and a user code
  (`ABCD-2345`) plus `verify_url` (`<server>/ui/move-grant`).
- Whoever can sign in to that server's UI (in mode `none`, anyone the UI already serves)
  types the code at `/ui/move-grant`, sees host, address and time, and approves or denies.
- `POST /v1/admin/grant/poll` hands the grant (`axlo_` + 32 random bytes) out once; it works
  for one hour, only on `/v1/admin/*` (it is not a token: `/v1` and `/mcp` refuse it).
- Grants and requests live in memory (`AdminGrants` in `AppState`), like UI sessions: the
  server runs one replica, and a restart simply forgets them. Only SHA-256 hashes of the
  device code and the grant are kept.
- `X-Axl-Admin-Secret: <AXL_ADMIN_SECRET>` is the scriptable alternative
  (`AXL_MOVE_FROM_SECRET`, `AXL_MOVE_TO_SECRET` in the CLI).
- A request with a bearer that is not a grant gets 403 (`owner required: an agent token
  cannot export or import…`), so a caller learns the token was seen and is the wrong kind.

### "Empty"

A target is empty when every **exported** table except `tokens` has zero rows. That is what
a freshly migrated server holds: no migration inserts rows on a new database, and nothing is
written at start. `tokens` may hold rows because a fresh local service gets this machine's
token from `axl install` before anything else; imported tokens are inserted beside them, and
an id or hash clash aborts the import. Tables that are not exported (enrollments, the GitHub
cache and health, the outbox) do not count. `blocking_rows` in `src/store/archive.rs` is the
one definition; `/v1/admin/info` reports it as `empty` and `blocking`.

## Archive format

Newline-delimited JSON, uncompressed: the crate depends on no compression library, and the
archive is streamed between servers rather than stored.

```text
{"type":"manifest","format":"axle-archive","format_version":1,"axle_version":"0.1.3",
 "migrations":[1,2,…,202611281200],"created_at":"2026-11-29T10:00:00.000000Z",
 "source_backend":"sqlite","tables":["projects",…],"counts":{"projects":3,…},
 "outbox_seq":4211,"token_hashes_included":true,"excluded":{"outbox":"rebuilt: …",…}}
{"type":"row","table":"projects","row":{"id":"…","key":"github.com/acme/web",…}}
…
{"type":"end","rows":18234}
```

- A row is an object keyed by column name with backend-neutral values: uuids as hyphenated
  text, timestamps as fixed-width UTC RFC 3339 (`…T09:00:00.000000Z`), integers and floats as
  numbers, booleans as booleans, JSON columns (`jsonb` / JSON text) embedded as JSON. Columns
  that hold JSON as plain text in both backends (`messages.options`) travel as that text.
  So a SQLite export imports into Postgres and back.
- Tables come in dependency order (`TABLES` in `src/store/archive.rs`); rows within a table in
  a fixed key order.
- `token_hashes_included: true` says `tokens.hash` holds real SHA-256 token hashes. The CLI
  says so before copying, so machines keep working after they repoint. A future importer that
  must not take credentials (a hosted service) can drop the hashes when this is set; nothing
  else depends on them.
- An import requires the same `format`, `format_version`, `axle_version` and migration list
  as the target (409 `version_mismatch` otherwise). This is deliberately strict: the
  archive's columns are the schema's columns.
- Lines are capped at 16 MiB.

## Table decisions

Every table the migrations create has exactly one decision in `TABLES`
(`src/store/archive.rs`). `tests/store_archive.rs::every_table_has_a_decision` reads the
migrated schema on both backends and **fails when a table has no decision**, and when an
exported table's columns differ from the spec (so a new column cannot be silently left out).
A new table therefore needs a line here and in `TABLES`; whichever of two parallel PRs
adding tables merges second adds its decision (the delegations work added `delegations`; settings step 3 added `review_findings` and
`task_prs.review_rounds`; delegations step 2 added `session_tools`; delegations step 3 added `stall_dismissals`; file reservations step 1 added `file_reservations`).

| Table | Decision | Why |
|---|---|---|
| `projects` | exported | incl. `merged_into` (deferred self-reference), local folder, adopt key |
| `project_aliases` | exported | old keys keep resolving |
| `tokens` | exported | hashes included (see manifest flag); labels, last use, revocation, `replaced_by` (machine names) |
| `host_aliases` | exported | a renamed machine's old host names (machine names), so its running bridges keep resolving |
| `agents` | exported | incl. `merged_into` for folded agents (deferred) |
| `agent_cursors` | exported | project-message read positions (`acked_seq` are message seqs, preserved) |
| `sessions` | exported | referenced by tasks, messages, usage, wake data; turn and wake state |
| `session_tools` | exported | each session's last reported tool and when (session history, for the Overview) |
| `tasks` | exported | everything incl. plans, block detail, requests, delivery stage; `parent_id`, `waiting_task_id`, `origin_task_id` deferred |
| `task_projects` | exported | extra participating projects |
| `task_links` | exported | related links |
| `task_events` | exported | append-only history |
| `task_workspaces` | exported | where work lives |
| `file_reservations` | exported | declared paths (advisory reservations); liveness is read from the task, so they need no adjustment |
| `delegations` | exported | subagent dispatches with the brief, `harness_agent_id` and paths (history); a stored `active` row arrives `lost` (ruling 14) |
| `stall_dismissals` | exported | stalls the human dismissed from Needs you (`kind`, `target_id`, `dismissed_at`), so they stay hidden on the target until new activity |
| `messages` | exported | with `seq` preserved; Postgres `search` is generated, SQLite FTS is rebuilt |
| `message_recipients` | exported | delivery, read and ack state |
| `settings` | exported | owner defaults and project overrides |
| `setting_events` | exported | append-only change log, `seq` preserved |
| `usage_records` | exported | token usage with costs |
| `usage_allocations` | exported | usage split across tasks |
| `project_wake_settings` | exported | headless limits |
| `runners` | exported | machines that can run headless |
| `wake_attempts` | exported | append-only; the caps count it |
| `server_settings` | exported | wake and headless pause switches |
| `project_delivery` | exported | stages and sources (no secrets) |
| `task_prs` | exported | linked PRs, CI and review state, review cursors and `review_rounds` |
| `review_findings` | exported | severity-badged review comments per PR: delivery state, not a secret |
| `task_stages` | exported | append-only stage history |
| `delivery_signals` | exported | append-only signal log |
| `delivery_versions` | exported | released versions |
| `outbox` | rebuilt | event hints for live streams, never read back; the target's counter moves past the source's highest seq so seq keeps increasing |
| `github_cache` | rebuilt | ETag cache; the poller refills it |
| `github_health` | rebuilt | the poller reports health again on its next pass |
| `messages_fts`, `messages_fts_config`, `_data`, `_docsize`, `_idx` | rebuilt | SQLite FTS5 index and its shadow tables; the insert trigger indexes each imported message |
| `sqlite_sequence` | rebuilt | SQLite AUTOINCREMENT counters; moved past imported seqs |
| `enrollments` | skipped | one-time codes and device logins: short-lived secrets, useless elsewhere |
| `delivery_hooks` | skipped | sealed webhook secrets; rotate each generic deploy hook on the new server |
| `_sqlx_migrations` | skipped | the target's own record; versions must match instead |

Secrets that are not tables never travel either: the GitHub token, the admin secret, UI
sessions and CSRF state (all in memory or configuration).

## Rulings

1. **Owner auth** is the admin secret or a new in-memory owner grant approved at
   `/ui/move-grant` (above). Agent tokens are refused with 403.
2. **"Empty"** means no rows in any exported table except `tokens` (above). `axl move
   --merge` later lifts this for a target that holds data, matching rows on their natural
   keys: [`2026-11-29-move-merge-design.md`](2026-11-29-move-merge-design.md).
3. **Conflicts abort.** Import uses plain INSERTs; any key or unique conflict (uuid, natural
   key, token hash) aborts and rolls back the whole transaction with an error naming the
   table and key. Nothing is ever skipped or overwritten. Tested by seeding a conflicting
   project key into a target (bypassing the emptiness check at store level) and a
   conflicting token hash (allowed past the check), asserting a full rollback on both backends.
4. **Outbox rows are not moved**; only the seq handling is (counter moved past the
   source's highest). The outbox is a write-only hint log; durable state is the record.
5. **Logical, typed rows rather than table dumps**, with the column list fixed by the spec and
   checked against the schema by a test; values normalised so archives cross backends.
6. **No compression**: the crate has no compression dependency and the archive is piped, not
   stored.
7. **Strict version match** (Axle version, format version and migration list) instead of
   cross-version imports; upgrade one side first.
8. **`--yes` repoints but does not stop** a local source; `--stop-source` does. Stopping is
   the only step that changes the source machine, so it takes an explicit flag in scripts.
9. **Repoint keeps the token**: the CLI writes the target URL into the config first, so
   `axl install --server <url> --force` finds the moved token valid and only reconfigures
   harnesses.
10. **`--to local` installs and starts the local service** when none answers; it must then
    hold an empty database (only this machine's token).
11. Records written to the source after the export snapshot stay on the source; the CLI
    reports how many. Stop agents' work first for a clean cut-over.
12. **An import is serialised with every write** (review P1 on #41): on Postgres the import
    lock, `MERGE_LOCK` exclusive and `EXCLUSIVE` table locks come before the emptiness
    check, in the import's transaction; on SQLite `BEGIN IMMEDIATE` does it. Without this,
    two imports with disjoint keys could both see an empty target and both commit, merging
    two servers' data. A deadlock with a single-statement write that waits on a table the
    import already locked is possible only while something writes to a target that should be
    idle; Postgres aborts one side and nothing partial is committed.
13. **Counts are verified before COMMIT, not after** (review P2 on #41): the server checks
    them in the import's transaction and returns them; the CLI compares them with the
    source's manifest and never re-counts the live target, so a target that writes rows of
    its own right after the commit does not make a finished move look failed. Tested in
    `tests/cli_move.rs::target_writes_after_commit_do_not_fail_the_move`.
14. **Running delegations arrive `lost`.** A delegation stored as `active` (shown `active`
    or `quiet`; `quiet` is computed from its last activity) is imported as `lost`: its
    subagent ran against the source and can never report to the target. The brief,
    `harness_agent_id`, `output_path` and every other column are kept as history. This is
    the only change an import makes to a row (`adjust_on_import`); the round-trip test checks
    it on both backends.
15. **Other machines repoint without logging in again** (review P2 on #41, round 4): when
    `axl login <url> --force` or `axl install --server <url> --force` switches servers with
    no `--code` and the machine has a saved token, it first calls `/v1/whoami` on the new
    server with that token; if accepted it keeps the token and only rewrites the config,
    otherwise it falls back to the normal login. The token is offered only over `https`, to
    a loopback `http` host (`localhost`, `127.0.0.0/8`, `::1`), or over `http` to the same
    normalised host and port the machine already used over `http`; never to another host in
    clear text, and never to a URL with userinfo. The decision uses the WHATWG-parsed URL
    (`client::url`, the parser reqwest uses) and the probe is sent to that same parsed URL,
    so a check and its request cannot disagree (round 6: a hand-split host let
    `http://attacker.example\@localhost` pass as loopback). `token_probe_url` and
    `client::url` are unit-tested with hostile URLs; accepted and rejected paths are tested
    in `tests/cli_login.rs` and `tests/cli_onboarding.rs`. The CLI's other loopback checks
    (`axl status`, the service's port bookkeeping) use the same parser.

## Left out

- Moving the generic deploy webhook secrets (`delivery_hooks`): they are secrets, and the
  brief keeps secrets out of the archive. Rotate each hook on the target.
- Cross-version imports and archive files on disk (`axl export > file`): the format allows
  both later; this change only pipes server to server.
- Putting the source in read-only mode during the copy.
- A UI entry point for the move; it is CLI-only, with the approval page in the UI.
