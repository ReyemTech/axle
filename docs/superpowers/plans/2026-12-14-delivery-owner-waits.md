# Delivery Owner Waits Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans and test-driven development. Steps use checkbox syntax for tracking.

**Goal** — Report p50, p90 and samples of the time work waits on the owner (ready to
merge, plan approval, blocked on you) on `/ui/metrics` and `GET /v1/metrics`.

**Architecture** — Pure rules in `store::delivery_waits`; a scoped `delivery_waits`
episodes table written by the delivery engine's projector (ready to merge, with the
readiness badge's rule) and by `insert_event` (plan and block episodes, from the task row);
exact percentiles computed on read by the metrics service.

**Spec** — [Delivery owner waits](../specs/2026-12-14-delivery-owner-waits-design.md)

## Constraints

One behaviour on both backends, tested with `store_matrix!`. The new scoped table follows
the migration rules in `AGENTS.md`. The current time comes from the clock or the
observation, never SQL. Only call the readiness function; do not restructure it.

## Steps

- [x] Add `src/store/delivery_waits.rs` with `ready_step`, `task_wait_changes`,
  `follows_event` and unit tests.
- [x] Add migration `202612142058_delivery_waits.sql` for both backends with the
  `task_events` backfill; add the table to `PURGE_ORDER`, the archive export and the
  project-merge remap (`tests/store_scope.rs`, `tests/pg_rls.rs`, `tests/store_archive.rs`).
- [x] Add the backend bodies (`record_ready_wait`, `task_delivery_waits`,
  `delivery_wait_samples`, `follow_task_event`), delegates, the metered delegate and the
  pausing-store delegate.
- [x] Call `delivery::engine::waits::track` from `Projector::project`
  (`tests/engine_project.rs`).
- [x] Write `tests/store_delivery_waits.rs`: stretches, stale readings, auto-merges, plan
  approvals, blocks, samples and the backfill.
- [x] Add `delivery.owner_waits` to `service::process_metrics` and the tables in
  `templates/process_metrics.html` (`tests/ui/process_metrics.rs`).
- [x] Document it in `docs/process-metrics.md`, `docs/http-api.md` and `docs/web-ui.md`.
