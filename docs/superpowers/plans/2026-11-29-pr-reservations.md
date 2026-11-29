# PR reservations (file reservations step 2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** a linked open PR's changed files become `pr` reservations, live while the PR is
open; overlaps say where they come from; two overlapping open PRs raise one Needs-you note.

**Spec:** [step 2 of the file reservations design](../specs/2026-11-29-file-reservations-design.md#step-2-reservations-from-a-prs-changed-files).

## Global Constraints

- No migration, no new table or column (`file_reservations` already allows `pr`).
- Store layout per AGENTS.md; every store behaviour gets a `store_matrix!` test.
- Docs in the same change; conventional commits; no attribution.

## Tasks

### Task 1: the rule (`src/store/reservations.rs`)

- [x] Unit tests: `pr_file_globs` (escaping, whitespace, braces skipped, dedupe) and the
  overlap rule reading escaped segments as literals.
- [x] `pr_file_globs`, escaped-literal segments, `Overlap::{declared, pr}`, `LiveReservation::pr`.

### Task 2: the store

- [x] `store_matrix!` tests in `tests/store_pr_reservations.rs`: write and replace, unchanged
  head and set writes nothing, guard (wrong head, closed PR, other number), clear, notes only
  with the event, liveness (delivering task live, PR closed / task done not live).
- [x] `record_pr_paths` in both backends, the `live!` rule split by source, `r_pr` number.

### Task 3: service and poller

- [x] `DeliveryService::apply_pr_files` (overlap notes to the human) and the clear in
  `apply_pr` on the transition from open.
- [x] `WorkKind::Files`, the paged read with its cap, `files_applied`. Tests in
  `tests/github_poller.rs` against the stub.

### Task 4: MCP and UI

- [x] `sources` / `pr` on overlaps (`tests/mcp_tools.rs`); Paths panel "From PR #N", source
  labels on overlap rows, chip tooltip (`tests/ui/reservations.rs`).

### Task 5: docs

- [x] `docs/mcp-tools.md`, `docs/web-ui.md`, `docs/concepts.md`, `docs/delivery.md`,
  (`src/install/instructions.md` unchanged: the rule is the same, the `overlap_note` says what a `pr` overlap means).
- [x] fmt, clippy, the full `cargo test --features pg-tests`.
