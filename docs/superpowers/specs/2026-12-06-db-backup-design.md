# `axl db backup`: a streaming server download

Status: built (PR #196). The implementation plan is
[`docs/superpowers/plans/2026-12-06-db-backup.md`](../plans/2026-12-06-db-backup.md). Axle
task `axl-394d2c42`; the owner approved option A before the build.

## Goal

Back up a SQLite Axle server from any machine that can reach it, with one command, while
the server runs. Docker and Kubernetes pods have no shell or `sqlite3`, so today a backup
means a helper container or scaling to zero. Nothing may stay behind on the server, and
the copy must be checked before the command reports success.

## Approaches considered

- **A. Streaming endpoint plus CLI, with a local fallback (chosen).** `GET
  /v1/admin/backup` writes a consistent copy and streams it. `axl db backup <path>`
  downloads it, or copies `DATABASE_URL` directly when that is set.
- **B. A signed, expiring download URL.** The server writes the copy and hands out a link.
  The copy then sits on disk until the link expires or is fetched, which needs its own
  expiry sweep. It also adds a second credential.
- **C. Local only.** `axl db backup` with `DATABASE_URL` only. This does not reach a server
  in a container, which is the case that needs it most.

## Server

- `GET /v1/admin/backup`, under the owner gate like `/v1/admin/export`. It is per-IP limited
  like the grant routes, and every backup is logged on stderr.
- SQLite: a new store method, `Store::sqlite_backup_into(path)`, runs `VACUUM INTO`. It
  reads one WAL snapshot, so writers carry on during the backup. The response is
  `application/vnd.sqlite3` with `Content-Length`, `X-Axl-Backup-Sha256` and
  `X-Axl-Schema-Version` (the highest applied migration).
- One backup at a time: a single-permit semaphore in `AppState`, held until the body ends.
  A second request gets 409 `backup_running`.
- PostgreSQL returns 501 `unsupported` and points to `pg_dump` as a superuser
  (`docs/deploy/backup.md`). The server does not shell out. The store method returns
  `StoreError::Unsupported` there.
- Scoped storage: a SQLite database holds one scope, so copying the whole file is right.

### Temp-file lifecycle and permissions

- The copy is written into a fresh directory next to the database,
  `<db>.axl-backup-<uuid>.tmp/`, created 0700. `VACUUM INTO` creates its file with the
  process umask (often 0644). Inside a 0700 directory no other user can open it while it is
  written. The copy is then chmodded to 0600.
- The response stream owns that directory and the semaphore permit. Dropping the body
  removes the directory and frees the permit: after the last byte, on a read error, or when
  the client disconnects mid-stream.
- A crash can still leave a directory behind, so `axl serve` sweeps
  `<db>.axl-backup-*.tmp` at start.
- The database path is read from `DATABASE_URL` exactly as SQLx opens it
  (`config::sqlite_url_file`). An in-memory database uses the system temp dir.

## Auth

The owner gate refuses agent tokens, so the CLI cannot use the machine's stored token. It
sends `AXL_ADMIN_SECRET` when that is set. Otherwise it asks for an owner grant with the new
purpose `backup`, approved at `/ui/move-grant` like `axl move` and `axl host rename`; the
grant flow is shared with `axl host rename`. A `backup` grant opens only
`/v1/admin/backup`. A `move` grant opens it too, since a move can already export everything.

## CLI

`axl db backup <path> [--no-browser]` (`src/cli/db.rs`):

- It refuses an existing `<path>` ("will not overwrite").
- It claims `<path>.part` with `create_new` and mode 0600, and arms the cleanup guard only
  after that succeeds. A concurrent backup to the same path therefore never deletes another
  backup's file.
- Remote mode resolves the server like other commands (`--server`, `AXL_SERVER_URL`,
  `axl server use`). It streams into `.part` and checks the size against `Content-Length`
  and the sha256 against the header. Any mismatch fails and keeps nothing.
- Local mode (with `DATABASE_URL`) opens the file with sqlx and runs no migrations. It runs
  `VACUUM INTO` inside a private 0700 directory, because SQLite refuses an existing file,
  even an empty one, then chmods the copy 0600 and renames it over `.part`. A PostgreSQL URL
  is refused with the `pg_dump` message.
- Publishing never replaces anything: `hard_link(.part, path)`, which fails if `path`
  exists, then `.part` is removed. A file system without hard links falls back to a checked
  rename.
- It opens the finished copy read-only, runs `PRAGMA integrity_check`, and prints the size,
  sha256 and schema version.

## Not doing

PostgreSQL dumps from Axle, scheduled backups, encryption of the file (store it
encrypted; see `docs/deploy/backup.md#security`), and restore through the server (restore
needs the server stopped).
