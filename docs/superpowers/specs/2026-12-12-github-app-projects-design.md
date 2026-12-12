# GitHub App projects: every repository an installation can see is a project in its workspace

Status: approved (owner, 2026-12-12; parent task axl-1fa2d93d, option A: import every
visible repository automatically). Built in five phases;
[the plan](../plans/2026-12-12-github-app-projects.md) tracks them. This document covers the
whole feature. Phase 1 (axl-fb57da51) builds the store; the later phases refine their own
sections when they are built.

"Workspace" is the **scope** (as in the [Fleets spec](2026-12-11-fleets-design.md)): one
owner, several workspaces. The UI and docs say "workspace"; the code says scope.

## Why

Today a project exists only once an agent has connected from a checkout of it
(`upsert_project` on first contact, keyed `host/owner/repo` as the bridge's
`normalize_origin` writes it). A workspace with a GitHub App installation already knows which
repositories it works with, but none of them can be a `task_request` target, carry delivery
settings or show in the UI until an agent happens to open one.

The owner's request: every repository visible to the workspace's App installation(s) becomes
a project in that workspace, and stays in sync. Later, a project may move to another
workspace or be visible in several; nothing built now may block that.

## What exists today

- **Projects** (`src/store/{sqlite,postgres}/projects.rs`): `upsert_project` inserts with
  `ON CONFLICT (scope_id, key) DO NOTHING`. `get_project_by_key` resolves a live key, then an
  alias (`project_aliases`, left by an adoption or a merge). `list_projects` skips merged
  projects. `local/<host>/<folder>` projects come from folders without a git remote.
- **Installations** live in `forge_accounts`, one row per (scope, forge, host, external id).
  `sync_installations` runs at startup, hourly, from the admin route, and on `installation`
  and `installation_repositories` webhooks.
- **Two bugs found on the way** (fixed in phase 2): an "all repositories" installation
  returns an empty repository list, and `installation_repos` stops silently at 30 pages
  (3,000 repositories), so a truncated listing would look like removed repositories. The
  hourly refresh also runs on every replica; it moves into the leader group (#273).

## Data

### `project_forge_repos` (new, scoped)

One row per repository an installation listed, linked to a project:

| Column | Meaning |
|---|---|
| `scope_id` | the workspace; RLS (`axl_scope`) on Postgres, the scope triggers on SQLite |
| `project_id` | the linked project; composite FK `(scope_id, project_id) → projects` |
| `forge`, `host`, `account_external_id` | the installation's account (`forge_accounts`) |
| `repo_id` | the forge's numeric repository id, stable across renames and transfers |
| `full_name` | `owner/name` when last seen |
| `visible` | the installation lists it now |
| `archived_upstream` | archived on the forge |
| `first_seen_at`, `last_seen_at` | the first and the latest listing that had it |
| `gone_at` | when a complete listing stopped having it (NULL while visible) |

The primary key is `(scope_id, forge, host, account_external_id, repo_id)`; an index on
`(scope_id, project_id)` serves the project reads. A link is never deleted: a repository
that disappears is marked gone, and one that comes back is visible again. The table is in
`PURGE_ORDER` (before `projects`), exported by `axl move` and handled by `--merge` (a link
of the same repository already on the target is kept).

### `projects.hidden_at` (new column)

Set when the human hides a project (`set_project_hidden`). Hiding a hidden project keeps
the first time; showing it clears the column. It travels with the project in an export.

### Computed, not stored

`Project` gains three computed fields, filled by every project read in the same statement
(per-row aggregates over the indexed links, no extra query per project):

- `source`: `GithubApp { account }` when the project has a link (the installation's account
  login, or its external id when the installation row is gone), else `Local` for a
  `local/…` project, else `AgentCheckout`.
- `app_visible`: `None` when no installation ever listed the repository; `Some(true)` when
  any link is visible; `Some(false)` when every link is gone.
- `hidden_at`.

## Sync: idempotent, never deletes

`Store::sync_forge_repos(ForgeRepoSync { forge, host, account_external_id, repos, complete,
run_started, now })` records one installation's listing, in transactions of 200
repositories (`FORGE_SYNC_CHUNK`). For each `ForgeRepoSeen { key, display_name, repo_id,
full_name, archived }`:

1. A `local/` key is skipped (counted, never created or linked).
2. The key resolves as `get_project_by_key` does: the live project of the key, else the
   project an alias names. If neither, the project the repository's most recently seen link
   names, under any account of the forge host (a repository renamed on the forge, or
   transferred between two installed accounts, keeps its project; the new account gets its
   own link, the old one goes on that account's next complete run; its new key is recorded as an
   alias of that project when no live project or alias holds the key, so a checkout of the
   renamed repository resolves there too). A merged project resolves to its survivor.
3. Only when nothing resolves is a project created, with the repository's display name and
   no delivery stages (so it costs the engine nothing until stages are turned on).
4. The link is upserted: `visible`, `last_seen_at = now`, `gone_at = NULL`, the current
   `full_name` and `archived_upstream`.

The outcome counts each repository once: `created` (a new project), `linked` (a new link on
an existing project, such as an agent's checkout or an alias's project), `refreshed` (the
link was visible), `back` (the link was gone and is visible again), and `skipped_local`.

**Only a complete listing marks repositories gone.** After the last chunk, when `complete`
is set, the installation's links with `visible` and `last_seen_at < run_started` become
`visible = false, gone_at = now` and are counted as `gone`. `run_started` is taken before
the first page is fetched, so every link this run wrote is newer than it. A
partial listing (a page error, the page cap) passes `complete = false` and marks nothing.
A removed or suspended installation is a complete, empty listing: all its links go.

Re-running the same listing changes nothing but `last_seen_at`. The store emits no event for
the sync: no projects-changed event exists today (only `ProjectMerged`). Phase 2's service
decides whether the UI needs one; until then pages re-read projects on load, and the
metered store clears its identity cache after each sync and each hide.

`Store::set_project_hidden(id, hidden, now)` sets or clears `hidden_at` (a merged project's
id names its survivor, as `get_project`); `NotFound` for an unknown project.

## Triggers (phase 2 and 3)

- Webhooks (`installation`, `installation_repositories`) always re-list rather than trust
  the payload.
- Startup, and a leader-only periodic reconcile (#273).
- `axl github repos sync` and an admin route. `axl github app sync` stays about App settings.
- "All repositories" installations are listed through the installation's own repository
  endpoint; past the page cap the listing errors and the sync runs with `complete = false`.
  Rate limits back off and leave the listing incomplete.

## Engine, autonomy, agents (phase 4)

- New projects get no delivery stages, so the engine does no work for them.
- The engine skips projects whose repository is no longer visible to any installation.
- Autonomy loops skip hidden and no-longer-visible projects, so hundreds of imported
  repositories do not slow every tick.
- Pickers leave out hidden and no-longer-visible projects. MCP `project_list` gains `source`
  and `include_hidden`. `task_request` to a hidden project still works, with a note in the
  reply.

## UI (phase 5)

- Projects list: a source chip ("GitHub App · acme", "local", "agent checkout") and filters
  for Active, Hidden, No longer visible and Archived on GitHub.
- Project page: Hide / Unhide, and "last seen via <installation>".

## Later: moving projects and multi-workspace visibility

Designed for now, not built.

- **Move a project to another workspace.** About 24 tables reference projects, and
  row-level security rules out a single `UPDATE … SET scope_id` (the scope triggers forbid it
  on SQLite too). A move builds on `axl move`'s archive export and `--merge` import: an
  export filtered to one project (its tasks, messages, history and links), imported into the
  target scope, where the merge already folds a project of the same key or alias. The source
  keeps a tombstone: the project is retired with an alias that names the move, so old
  references still resolve and say where the project went.
- **Multi-workspace visibility.** One project row **per scope**, tied together by the
  forge's `repo_id`. When one installation is bound in two workspaces, each workspace gets
  its own project and its own links. A later cross-workspace view reads at the server level,
  joining projects of different scopes on `(forge, host, repo_id)`. There is no scope list on
  projects and no join table across scopes, so RLS, the scope triggers, purge and the
  archive stay per scope.
- **What the build now keeps to:** links are keyed on `repo_id` and are scoped; project
  identity is never derived from the installation; projects never carry a scope list; and
  nothing cascades a delete.

## Testing

Phase 1 (`tests/store_projects.rs`, `store_matrix!` on both backends): an idempotent re-run;
an agent's project linked, not duplicated; an alias resolving to its live project; `local/`
keys untouched; a partial listing marking nothing gone; gone, then back; a complete listing
over two chunks (450, then 250 repositories) marking only the unseen gone, and leaving
another installation's links alone; `set_project_hidden`; and source and visibility on
`list_projects`. The scope, RLS, isolation, archive and purge suites count the new table.
