# Dependency Stages Implementation Plan

**Goal** — Dependencies wait for the delivery stage they need (`until`), defaulting to
`released` across projects that publish releases.

**Spec** — [Dependency stages](../specs/2026-12-11-dependency-stages-design.md)

**Tech stack** — Rust, sqlx (SQLite and Postgres), rmcp, Axum and Askama.

## PR 1: `until` (DW 1/4)

- [x] `DependUntil` with `rank()` and `satisfied()`; `until` on `BlockDetail` and `TaskLink`;
      `Reached` gains `Released` and `Deployed`.
- [x] Migration `202612110222_dependency_until.sql` (both backends): `tasks.waiting_until`,
      `task_links.until_stage`, CHECK, `NULL` = merged, no row writes; archive columns.
- [x] `link_satisfied!` per backend, used by the claim gate, `UNSATISFIED_SQL`,
      `unsatisfied_blockers_of`, `wait_allowed` and `unblock_waiting`.
- [x] `unblock_done` reads the blocker's stage detail and project key; `Unblocked` and the
      event payloads carry `stage`, `version`, `url`; capped and quoted in the notes.
- [x] Relate writes `until`; a changed `until` re-arms; `previous_until` in `related` and
      `block_updated`.
- [x] Service: `BlockInput.until`, `NewTask.blocked_until`, `relate_with`, `default_until`,
      `WaitAlreadySatisfied`, `UntilWithoutDependency`.
- [x] MCP: `waiting_on.until`, `related[].until`, `blocked_until`, `task_get` labels.
- [x] UI: dependency label, Link a task stage select.
- [x] Tests: `tests/store_dependency_until.rs` (store matrix), `delivery_signals`,
      `mcp_tools`, `ui/links`, `store_isolation` (Postgres scopes).
- [x] Docs: concepts, mcp-tools, delivery, web-ui, blocked-by addendum.

## PR 2: DependencyReady wake (DW 2/4)

- [ ] A `DependencyReady` wake trigger for a dependent freed by a stage move.
- [ ] `NotRouted` reasons for a freed dependent that was not woken.
- [ ] The creator exclusion only for cross-project dependencies.

## PR 3: Dependency notices (DW 3/4)

- [ ] A `dependency_notices` ledger (scoped table, both backends).
- [ ] FYI notes to related and follow-up tasks when their linked task reaches a stage.

## PR 4: Release detail in the UI (DW 4/4, after #271)

- [ ] The release URL on the task page's Dependencies rows.
- [ ] Engine Activity lists what each release freed.
