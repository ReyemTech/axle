# Delivery Follow-up Rate Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans and test-driven development. Steps use checkbox syntax for tracking.

**Goal** — Report merges reverted or fixed forward within 7 days, per 1,000 merges, on
`/ui/metrics` and `GET /v1/metrics`.

**Architecture** — Pure rules in `delivery::followups`; scoped `delivery_merges` and
`delivery_merge_files` facts written by the delivery engine's observer, with follow-ups
relinked in the write transaction; a set-based outcome read for the metrics service.

**Tech stack** — Rust, sqlx, SQLite and Postgres, Axum and Askama.

**Spec** — [Delivery follow-up rate](../specs/2026-12-14-delivery-followup-rate-design.md)

## Constraints

One behaviour on both backends, tested with `store_matrix!`. New scoped tables follow the
migration rules in `AGENTS.md` (triggers, row-level security, scope indexes, purge order).
The current time comes from the clock, never SQL. A failed fact write must fail the
observation so it is retried. Keep the UI within `DESIGN.md`.

## Review focus

Revert and fix-forward linking at the window edges, relinking after an out-of-order write,
stale observations, project attribution after a later task link, file-list completeness
(more than 100 files, renames, transient read failures) and the backfill on both backends.

## Rules

- [x] Add `src/delivery/followups.rs` with `revert_marks`, `is_fix_title`,
  `counted_path`, `link`, `relink` and `count`, and unit tests (`cargo test --lib
  followups`).

## Facts and writer

- [x] Write `tests/store_delivery_merges.rs` matrix tests: reverts by commit or number,
  fix-forwards by overlap, the 7-day window, one credit per fix, release PRs left out,
  relinking, stale writes, kept mergers, revert marks and `body_read`, project
  attribution, and the backfill.
- [x] Add migration `202612132230_delivery_merges.sql` for both backends, with the
  backfill. Add both tables to `PURGE_ORDER`, the archive export and the project-merge
  remap (`tests/store_archive.rs`, `tests/store_archive_merge.rs`, `tests/store_scope.rs`,
  `tests/pg_rls.rs`).
- [x] Add `src/store/delivery_merges.rs` and the backend bodies, delegates, the metered
  delegate and the pausing-store delegate.
- [x] Call `delivery::engine::merges::record` from `Observer::upsert` before the snapshot
  is stored, failing the write on a store error.

## Observation completeness

- [x] Carry the PR body (`BODY_MAX`) in the snapshot for revert lines.
- [x] List a merged PR's files over REST when the GraphQL page is cut and no list is
  recorded at its head (`tests/engine_github.rs`).
- [x] Keep a renamed file's old path in the merge's files.
- [x] List a merged PR's files when the GraphQL page names a rename or copy, so its old
  path is recorded (`merged_rename_lists_its_files_and_links_the_old_path`).
- [x] Fail the snapshot on a transient file-list read failure so the merge is retried
  (`merged_file_list_read_failure_is_retried`).

## Service, routes and docs

- [x] Add `delivery.followups` to `service::process_metrics` with the previous period
  and 12 weeks, and the Delivery health table in `templates/process_metrics.html`
  (`tests/ui/process_metrics.rs`).
- [x] Document the definitions in `docs/process-metrics.md`, the JSON in
  `docs/http-api.md` and the page in `docs/web-ui.md`.
- [x] Run `cargo fmt --check`, Clippy with `pg-tests`, and the store, engine, UI and
  archive tests on both backends.
