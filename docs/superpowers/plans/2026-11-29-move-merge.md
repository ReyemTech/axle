# `axl move --merge` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement
> this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `axl move --merge [--dry-run]` imports an archive into a server that already holds
data, matching rows on their natural keys, remapping ids, shifting sequence numbers, in one
transaction (or rolled back for a dry run).

**Architecture:** The merge decisions live once, in `src/store/archive/merge.rs`: a `Merger`
that rewrites, shifts and matches each archive row through a small `MergeDb` trait (find a
row by columns, update a row, read a max). Each backend implements `MergeDb` over its import
transaction and calls the merger from its existing import loop. HTTP adds `?merge=true` and
`?dry_run=true` to `POST /v1/admin/import` and `import_modes` to `/v1/admin/info`; the CLI
adds `--merge` and `--dry-run`.

**Spec:** [`docs/superpowers/specs/2026-11-29-move-merge-design.md`](../specs/2026-11-29-move-merge-design.md).

## Global Constraints

- No migration. The archive format version stays 1.
- Store tests are `store_matrix_raw!` (one store) or the archive tests' `pair_matrix!` (two),
  so every case runs on SQLite and Postgres.
- A plain import (no `merge`) behaves exactly as before; the existing archive tests stay
  green unchanged except for the new `ImportPlan` field.
- Conventional commits. No AI or tool attribution.

## Tasks

### Task 1: store merge, test first

**Files:** `tests/store_archive_merge.rs` (new), `src/store/archive.rs`,
`src/store/archive/merge.rs` (new), `src/store/{sqlite,postgres}/archive.rs`,
`tests/store_archive.rs` (the new `ImportPlan` field).

- [x] Tests, one per conflict class, each on both backends, with the archive built in memory
  and the target seeded through raw SQL: project key (and alias), agent, host alias, token
  hash, seq shift with cursors (higher wins), settings newer-wins in both directions with the
  recorded event, unmatched rows imported with their own id and remapped references (UUID,
  text scope, JSON), usage records with their allocations, rollback on a failing row, dry run
  writes nothing and reports the same as the real run.
- [x] `ImportPlan.merge: Option<MergeOptions { dry_run, now }>`, `ImportOutcome::Merged(MergeReport)`.
- [x] `Merger` + `MergeDb` in `store/archive/merge.rs`; the backends' import loops call it,
  insert its extra rows, count `imported + added`, and roll back a dry run.
- [x] A full-dataset merge (`pair_matrix!`): the archive tests' rich seed merged into a
  target that holds overlapping data, every table, all four backend pairs.

### Task 2: HTTP

**Files:** `src/http/admin.rs`, `tests/http_admin.rs`.

- [x] `?merge=true&dry_run=true` on import (400 for `dry_run` alone), the merge reply,
  `import_modes` in info, `not_empty_text` suggesting `--merge`.

### Task 3: CLI

**Files:** `src/cli/move_cmd.rs`, `src/main.rs`, `tests/cli_move.rs`.

- [x] `--merge`, `--dry-run`; the capability check; the dry-run summary; the interactive
  offer; verification `imported + matched == sent`.
- [x] End to end against two in-process servers: a dry run writes nothing, a merge into a
  non-empty target folds the shared project, the plain move's refusal names `--merge`, and
  the interactive offer merges on yes.

### Task 4: docs

**Files:** `docs/cli.md`, `docs/http-api.md`, the move spec's cross-reference.

- [x] Flags table, the merge section, the import route's parameters and reply.

## Review Focus

1. **A matched row's id reaches every reference**: UUID columns, `settings.scope`, JSON
   columns, deferred self-references (Task 1 `unmatched_rows_import_with_remapped_refs`).
2. **Sequence shift**: no source message lands below a target message; cursors keep their
   meaning (Task 1 `seq_shift_and_cursors`).
3. **Dry run writes nothing**, on either backend, and reports what the real run does (Task 1
   `dry_run_writes_nothing`, Task 3).
4. **An older target** cannot be asked to merge (Task 3, the `import_modes` check).
