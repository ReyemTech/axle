# Advisory file reservations (step 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Agents declare the paths a task touches; Axle warns about overlaps with other live
work in the same project. Warn only, never block.

**Spec:** [`docs/superpowers/specs/2026-11-29-file-reservations-design.md`](../specs/2026-11-29-file-reservations-design.md).

## Global Constraints

- One migration, `202611291752_reservations.sql`, same name in both directories.
- Store layout per AGENTS.md: trait in `src/store/mod.rs`, shared types and the overlap rule in
  `src/store/reservations.rs`, bodies in `src/store/{sqlite,postgres}/reservations.rs`,
  delegates in each backend `mod.rs` and `tests/common/pausing_store.rs`.
- Every store behaviour gets a `store_matrix!` test.
- Docs in the same change; conventional commits; no attribution.

## Tasks

### Task 1: the rule (`src/store/reservations.rs`)

- [x] Unit tests first: validation (limit, absolute, `..`, empty, whitespace, bad glob,
  normalisation, dedupe) and overlap edge cases (`src/store/**` vs
  `src/store/sqlite/tasks.rs`, `tests/*.rs` vs `tests/ui/main.rs`, disjoint dirs, literal
  directory, `**` in the middle, extensions, braces, classes).
- [x] `normalize_paths`, `globs_overlap`, `overlaps_with`.

### Task 2: the store

- [x] Migration (both backends), archive export entry and the move spec's table line.
- [x] `store_matrix!` tests (`tests/store_file_reservations.rs`): holder declares, replace
  records added/removed, unchanged set records nothing, non-holder refused, liveness (expiry,
  release, done, takeover, same-agent reclaim), project filter, project fold and agent fold.
- [x] `declare_paths` and `live_reservations` in both backends; the agent fold rewrites
  `file_reservations.agent_id`.

### Task 3: service and MCP

- [x] `TaskService::declare_paths`, `check_declare` and `reservations`; `TaskEventKind::PathsDeclared`.
- [x] `paths` on `task_claim` and `task_update`; `paths` / `overlaps` in the response, title
  framed. Tests in `tests/mcp_tools.rs`.

### Task 4: UI

- [x] Task page Paths panel with Overlaps; `overlaps N` chip on detailed and compact cards.
  Tests in `tests/ui/reservations.rs`.

### Task 5: instructions and docs

- [x] `src/install/instructions.md`, MCP `INSTRUCTIONS`, re-bless the install fixtures.
- [x] `docs/mcp-tools.md`, `docs/web-ui.md`, `docs/concepts.md`.
- [x] fmt, clippy, the full `cargo test --features pg-tests`.
