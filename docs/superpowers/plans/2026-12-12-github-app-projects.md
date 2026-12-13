# GitHub App projects — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** every repository a workspace's GitHub App installations can see is a project in
that workspace, kept in sync, never deleted when it disappears, and costing the engine
nothing until its delivery stages are turned on.

**Spec:** `docs/superpowers/specs/2026-12-12-github-app-projects-design.md`.

**Task:** axl-1fa2d93d (parent, plan approved with option A: import automatically). Every
phase below is its own Axle subtask and PR, with the subtask's short id in the branch name.

## Global constraints

- **Store changes** go in both backends with `store_matrix!` tests. Each new method also gets
  its delegates in both `mod.rs`, the timed delegate in `store/metered.rs` (clearing the
  identity cache when it changes projects), and `tests/common/pausing_store.rs`.
- **Migrations** are named `YYYYMMDDHHMM_name.sql` (UTC), with the same file in
  `migrations/sqlite/` and `migrations/postgres/`. A new scoped table carries:
  - `scope_id`;
  - on SQLite, its two scope triggers;
  - on Postgres, forced RLS with the `axl_scope` policy and composite foreign keys;
  - an entry in `PURGE_ORDER` and a `Decision` in the archive catalogue (with its merge rule).
- **Time is computed in Rust** and passed in.
- **Never delete a project or a link.** A repository that disappears is marked gone.
- **Only a complete listing marks anything gone.**
- **Docs in the same PR:** `docs/github-app.md` or `docs/delivery.md`, `docs/cli.md`,
  `docs/web-ui.md`, `docs/mcp-tools.md`, as each phase makes something visible.

## Merge order

| # | Phase | Task | PR | Depends on | Status |
|---|---|---|---|---|---|
| 1 | Store: `project_forge_repos`, `projects.hidden_at`, `sync_forge_repos`, `set_project_hidden`, spec | axl-fb57da51 | #338 | — | in review |
| 2 | GitHub listing and reconcile service | axl-974affe9 | #340 | 1 | in review |
| 3 | `axl github repos sync` CLI and admin API route | axl-4baade84 | — | 2 | in review |
| 4 | Pickers, MCP `project_list`, engine filter, autonomy skip | axl-baccbc78 | — | 1 | planned |
| 5 | Projects UI: source chips, filters, Hide/Unhide | axl-141c1b5b | — | 1, 4 | planned |

Phases 2 and 3 touch the GitHub client and service; 4 and 5 touch the project reads in the
UI and MCP. 4 lands before 5 (both change `src/ui/` project lists).

## Phase 1: store (axl-fb57da51)

**Files:** `migrations/{sqlite,postgres}/202612121922_project_forge_repos.sql`,
`src/domain.rs` (`ProjectSource`, the computed `Project` fields), `src/store/projects.rs`
(`ForgeRepoSeen`, `ForgeRepoSync`, `ForgeRepoSyncOutcome`, `FORGE_SYNC_CHUNK`),
`src/store/{sqlite,postgres}/projects.rs`, the delegates, `src/store/scopes.rs`
(`PURGE_ORDER`), `src/store/archive.rs` and `archive/merge.rs`, `tests/store_projects.rs`,
`tests/common/archive_seed.rs`, and the table counts in `tests/pg_rls.rs`,
`tests/store_scope.rs` and `tests/store_archive.rs`.

- [x] Migration: the scoped `project_forge_repos` table and `projects.hidden_at`.
- [x] `Project.source`, `hidden_at`, `app_visible`, filled by every project read through
  per-row aggregates over the indexed links (no extra query per project).
- [x] `sync_forge_repos` in chunks of 200: resolve by live key, alias, then existing link;
  create only when nothing resolves; skip `local/` keys; upsert the link; mark gone only
  after a complete listing.
- [x] `set_project_hidden`.
- [x] Purge order, archive export, merge rule (the target's link is kept), seed row.
- [x] Tests: idempotent re-run, link an agent's project, alias, `local/` untouched, partial
  run marks nothing gone, gone then back, two chunks with a complete run, hide, source and
  visibility on `list_projects`.
- [ ] Event: none emitted (no projects-changed event exists); phase 2 decides.

## Phase 2: GitHub listing and reconcile service (axl-974affe9)

- [x] List repositories of "all repositories" installations too (the installation's own
  repository endpoint), not only "selected".
- [x] `installation_repos` returns an error past the page cap instead of stopping silently;
  the sync then runs with `complete = false`.
- [x] Back off on rate limits; an interrupted listing is incomplete.
- [x] `service::forge_projects`: list each bound installation, map each repository to
  `ForgeRepoSeen` (the key as `normalize_origin` writes it), call `sync_forge_repos` with
  `run_started` taken before the first page. A removed or suspended installation syncs an
  empty, complete listing.
- [x] Hooks: the `installation` and `installation_repositories` webhooks re-list; startup;
  a leader-only periodic reconcile (#273), replacing the hourly refresh on every replica.
- [x] A projects-changed event for the UI: built in phase 4 (`ProjectsChanged`).
- [x] Tests on a stub GitHub: pagination, the cap, all-repositories installations, removal.

## Phase 3: CLI and admin API (axl-4baade84)

- [x] `axl github repos sync` (per installation or all), printing the outcome counts.
- [x] The admin route it calls. `axl github app sync` stays about App settings.
- [x] `docs/cli.md`.

## Phase 4: pickers, MCP, engine, autonomy (axl-baccbc78)

- [x] Pickers leave out hidden and no-longer-visible projects (the current choice stays).
- [x] MCP `project_list` gains `source` and `include_hidden`; `docs/mcp-tools.md`.
- [x] `task_request` to a hidden project works, with a `project_note` in the reply.
- [x] The engine skips projects whose repository no installation can see.
- [x] Autonomy loops skip hidden and no-longer-visible projects; the tick also skips
  projects with no open, claimed or planning task (three task reads per pass).
- [x] `ProjectsChanged` event, published after a listing that changed projects and by
  `forge_projects::set_project_hidden` (phase 5's Hide / Unhide calls it).

## Phase 5: Projects UI (axl-141c1b5b)

- [ ] Source chip on the projects list; filters Active, Hidden, No longer visible, Archived on
  GitHub (text on every chip, per `PRODUCT.md`).
- [ ] Project page: Hide / Unhide (CSRF), "last seen via <installation>".
- [ ] `docs/web-ui.md`; UI tests in the projects module.

## Later (designed, not planned)

- **Move a project to another workspace:** an `axl move` export filtered to one project,
  imported with `--merge` into the target scope, and a tombstone alias left in the source.
- **Multi-workspace visibility:** one project row per scope, linked across scopes by
  `repo_id`; a server-level cross-workspace view. No scope list on projects, so RLS, purge
  and the archive stay per scope.
