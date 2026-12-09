# Process Metrics Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans and test-driven development. Steps use checkbox syntax for tracking.

**Goal** — Ship the approved process metrics page and API.

**Architecture** — Scope-controlled store read models aggregate lifecycle and
poller observations. One service implements the filter and snapshot semantics
for both routes.

**Tech stack** — Rust, sqlx, SQLite and Postgres, Axum and Askama.

**Spec** — [Process metrics](../specs/2026-12-09-process-metrics-design.md)

## Constraints

Use Axle's existing authenticated route groups and design system. Store
timestamps are supplied by the existing clock or poller. Keep state changes
and observation writes in the same transaction. Keep task-event behavior.
Run the same store tests against each supported backend.

## Review focus

Audit project and scope isolation, implied delivery stages, old failure
episodes that close in-window, repeated failure-set readings, and empty
duration samples.

## Observation history

- [x] Add `tests/store_process_metrics.rs` with matrix coverage for review counter
  increases and failing sets, including repeat and head-change behavior.
- [x] Confirm the expected missing observations or contract failure.
- [x] Add paired scoped migrations and observation helpers in
  `src/store/{sqlite,postgres}/process_metrics.rs`. Call them from the existing
  transactional GitHub write paths. Add the scoped tables to purge ordering.
- [x] Run the matrix and existing GitHub tests.

## Read model and service

- [x] Test period bounds, project attribution, implied stages, stall inputs,
  and separate handling of duration ages.
- [x] Run tests before implementing their matching reads and filter behavior.
- [x] Add `src/store/process_metrics.rs`, backend set-based reads, Store delegation,
  and `src/service/process_metrics.rs`. Roll up stage samples and PR episodes in SQL.
- [x] Run the focused store and service tests.

## Routes and docs

- [x] Add authentication and shared filter assertions for the API and UI.
- [x] Confirm the unregistered routes fail the new tests.
- [x] Register the handlers and add the Askama template in
  `templates/process_metrics.html`. Document metrics in the UI and HTTP API docs.
- [x] Run focused HTTP and UI tests, format, full SQLite tests, Postgres
  feature Clippy, and Postgres tests when the database is available.
- [x] Review the diff and commit the documentation and tested feature.
