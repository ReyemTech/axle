# Implementation Plan: Task Sizing and Agent Fit

## Overview

Implement the contract in [the task sizing and routing spec](../specs/task-sizing-and-routing.md) as independently reviewable vertical slices. The plan adds explicit task sizing and requirements, editable declared capability profiles, soft fit ranking with aging/show-all, and UI/docs while preserving existing claim gates and host concurrency behavior.

## Architecture decisions

- Keep task and profile validation/rules in services; handlers and MCP tools adapt inputs and outputs.
- Extend the shared store contract and implement equivalent behavior in SQLite and PostgreSQL.
- Treat size and requirements as task data; append estimate revisions to task history.
- Keep fit advisory and compute it only after existing eligibility checks. Claim execution rechecks hard gates atomically/through existing guarded paths.
- Reuse `work.max_parallel_builds` only in its existing host concurrency role.
- Prefer one shared capability/requirement type and fit function to prevent UI, MCP, API, and autonomy from diverging.

## Dependency graph

```text
Capability/size contract + shared validation
   ├── paired persistence migration and store methods
   │     └── service create/edit/profile + eligibility/fit calculation
   │            ├── HTTP and MCP surfaces
   │            ├── UI creation/detail/profile/show-all
   │            └── autonomous pickup integration
   └── docs and acceptance coverage across slices
```

## Stages

### Stage 1: Freeze shared data contract and rubric

**Deliverable:** shared enums/DTO shapes, capability identifiers, validation limits, default behavior, and deterministic fit/aging contract finalized in code-facing types or internal design notes.

**Files likely touched:**

- `src/store/tasks.rs` (shared task size/requirement types if store-owned)
- `src/store/agents.rs` (profile types if store-owned)
- `src/service/tasks.rs` or a focused `src/service/task_fit.rs` (validation and fit rules)
- `src/service/mod.rs` (module export if a new module is added)
- `docs/superpowers/specs/task-sizing-and-routing.md` (resolve open choices)

**Acceptance:** XS through XL ordering is explicit; IDs and size limits are bounded; unknown/incapable semantics and score/aging are deterministic; default M is fixed; fit output contains no private profile note.

**Verification:** focused unit tests for parsing, validation, capability matching, ranking ties, aging bounds, and show-all inclusion. No persistence or external surface work in this stage.

**Dependencies:** none.

**Scope:** M.

### Stage 2: Persist task size, requirements, and estimate history

**Deliverable:** paired migration and store support for task fields/defaults and append-only estimate revision history.

**Files likely touched:**

- `migrations/sqlite/YYYYMMDDHHMM_task_sizing.sql`
- `migrations/postgres/YYYYMMDDHHMM_task_sizing.sql`
- `src/store/mod.rs`
- `src/store/tasks.rs`
- `src/store/sqlite/tasks.rs`
- `src/store/postgres/tasks.rs`
- `src/store/sqlite/mod.rs`
- `src/store/postgres/mod.rs`
- `tests/common/pausing_store.rs`
- `tests/store_tasks.rs` or `tests/store_isolation/tasks.rs`

**Acceptance:** old rows become M with empty requirements; inserts persist explicit fields; estimate revisions atomically update current value and append prior/new/actor/time/rationale; both backends match.

**Verification:** store matrix covers backfill-compatible inserts, revision event history, invalid/no-op revision rejection at service boundary where appropriate, and SQLite/PostgreSQL parity; run `cargo test --test store_tasks` and `cargo test --test migrations` (plus PostgreSQL matrix when available).

**Dependencies:** Stage 1. Migration timestamp must be chosen when authored; do not depend on another pending migration.

**Scope:** L; split migration/store schema from event/revision storage if implementation exceeds one focused session, preserving this dependency order.

### Stage 3: Service behavior for creation, editing, profile, and fit

**Deliverable:** shared service rules for task inputs, estimate rationale/history, capability profile authorization/validation, eligibility requirement evaluation, and advisory ranking.

**Files likely touched:**

- `src/service/tasks.rs`
- `src/service/agents.rs` or focused `src/service/agent_profile.rs`
- `src/service/mod.rs`
- `src/store/mod.rs` (trait methods if not completed in Stage 2)
- `tests/service_tasks.rs` (or existing task service test module)
- `tests/service_agents.rs` (or focused profile test module)

**Acceptance:** every caller path shares the same validation; unknown remains eligible/lower-fit; incapable fails only explicit requirement; fit never grants access; old callers default to M/empty requirements; estimate edits require rationale.

**Verification:** service tests for authorization, validation limits, requirement combinations, estimate history calls, deterministic fit/aging, and show-all; existing task service tests remain valid.

**Dependencies:** Stage 1 and Stage 2.

**Scope:** L; profile service and task-fit/rules may be separated if each remains an independently verifiable slice.

### Stage 4: Expose task fields and profile APIs through HTTP and MCP

**Deliverable:** backward-compatible request/response fields and authenticated profile read/update plus task fit/show-all response semantics.

**Files likely touched:**

- `src/http/v1/tasks.rs` (or current task route module)
- `src/http/v1/agents.rs` (or current agent route module)
- `src/mcp/tools/tasks.rs` (or current task tool module)
- `src/mcp/tools/agents.rs` (or current agent tool module)
- `src/mcp/mod.rs` (tool registration if required)
- `tests/http_tasks.rs`
- `tests/mcp_tasks.rs`

**Acceptance:** omitted fields remain accepted; new fields serialize consistently; identity remains session-derived; profile access obeys existing authorization; response explanations do not disclose notes; show-all returns all hard-eligible tasks.

**Verification:** HTTP and MCP tests for legacy/new payloads, invalid values, auth boundaries, defaults, and task visibility/show-all behavior.

**Dependencies:** Stage 3.

**Scope:** L; HTTP and MCP are separate deliverables after the service contract is stable.

### Stage 5: UI estimate, profile editing, and show-all discovery

**Deliverable:** task create/detail/edit controls, capability profile settings, fit explanation, and lower-fit show-all path.

**Files likely touched:**

- `src/ui/actions.rs`
- `src/ui/tasks.rs` (or relevant board/detail module)
- `src/ui/agents.rs` or `src/ui/settings.rs`
- `templates/` task creation/detail/edit templates
- `templates/` agent profile template
- `tests/ui/tasks.rs`
- `tests/ui/agents.rs` (or current profile/settings UI module)
- `static/` only if existing CSS components cannot express the controls

**Acceptance:** rubric is discoverable; estimate revision requires rationale; unknown profile state is clear; fit and size are visually distinct; show-all is accessible; no color-only meaning; light/dark and keyboard behavior follow `DESIGN.md`.

**Verification:** UI integration tests for form validation, defaults, revision history display, profile access, and show-all. Manual review of representative light/dark task and profile views.

**Dependencies:** Stage 3; Stage 4 API may be built concurrently only if UI shares the service layer directly and the route contract is settled.

**Scope:** L; split task forms and profile/routing UI if useful.

### Stage 6: Integrate autonomous pickup and regression coverage

**Deliverable:** autonomous pickup uses shared eligibility and fit ordering while retaining wake/session rules and host busy limits.

**Files likely touched:**

- `src/service/autonomy/mod.rs`
- `src/service/autonomy/rules.rs`
- `tests/autonomy_pickup.rs`
- `tests/wake_router.rs` if shared claim behavior needs coverage

**Acceptance:** explicit incapable requirement excludes a candidate; capable match ranks higher; unknown remains eligible; aging/show-all prevent starvation for interactive discovery; no task size or fit score bypasses `work.max_parallel_builds` or other gates.

**Verification:** focused autonomy tests for match ordering, unknown behavior, and unchanged host limits; run relevant autonomy and wake test binaries.

**Dependencies:** Stage 3; persistence and service behavior must be complete.

**Scope:** M.

### Stage 7: User documentation and end-to-end compatibility pass

**Deliverable:** user-facing docs describe size rubric, defaults, requirements, declared profiles, privacy, advisory fit, aging/show-all, and unchanged concurrency semantics.

**Files likely touched:**

- `docs/mcp-tools.md`
- `docs/web-ui.md`
- `docs/concepts.md`
- `docs/configuration.md` only if actual configuration is introduced
- `tests/migrations.rs` and relevant API/UI/service test files for final gaps

**Acceptance:** docs match actual behavior and examples; API compatibility is documented; no unsupported hardware collection claim; acceptance criteria from the spec are covered across test layers.

**Verification:** `cargo fmt --check`, focused test binaries, `cargo test --test migrations`, and `cargo clippy --all-targets --features pg-tests -- -D warnings` for the completed implementation; full test suite in the final integration pass subject to available PostgreSQL configuration.

**Dependencies:** Stages 2–6.

**Scope:** M.

## Checkpoints

### Contract checkpoint (after Stage 1)

- Shared types and validation choices reviewed against current store/service patterns.
- No hardware collection or concurrency-policy change has entered the design.

### Persistence/service checkpoint (after Stages 2–3)

- SQLite and PostgreSQL store matrix passes.
- Legacy defaults and append-only estimate revision are demonstrated.
- Service tests establish hard gates versus soft fit.

### Surface/autonomy checkpoint (after Stages 4–6)

- HTTP, MCP, UI, and autonomous pickup share semantics.
- Show-all and aging prevent fit-based starvation.
- Existing claim and host-limit tests pass.

### Completion checkpoint (after Stage 7)

- User docs reflect implemented behavior.
- Formatting, clippy, migrations, targeted tests, and full available test suite pass.
- Review confirms no accidental profile leakage or implicit hardware collection.

## Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Fit ranking becomes an accidental hard gate | Eligible work is hidden or stranded | Centralize hard eligibility; add show-all; test all eligible tasks remain reachable; age ranking penalty down. |
| Capability catalog is too vague or too specific | Poor matches or high creator friction | Start with bounded stable identifiers and explicit requirements; permit unknown; keep catalog extensible. |
| Score tuning is arbitrary | Unpredictable routing | Document deterministic buckets/weights; test ordering and aging; make fit explanation inspectable. |
| SQLite/PostgreSQL semantics drift | Backend-specific behavior | Paired migrations and `store_matrix!` tests for all persistent rules. |
| Estimate revisions erase calibration history | Loss of auditability | Append event and update current estimate in one transaction; test event sequence. |
| Private profile notes leak through fit responses | User trust and privacy impact | Return only match category/reason codes; API tests assert notes are absent. |
| Legacy callers break on required fields | Existing integrations fail | Default omitted size to M and requirements to empty; test old request shapes. |
| Autonomy ranking conflicts with existing busy/session policy | Over-allocation or starvation | Integrate after the shared service contract; preserve existing gates and `work.max_parallel_builds` tests. |

## Parallelization and blockers

- Stages 1–3 are sequential because persistence and every surface need one settled type and rule contract.
- After Stage 3, HTTP, MCP, UI, and autonomy can proceed in parallel only if each owns distinct files and shares the same service contract. The UI may depend directly on services; no duplicate rules in handlers.
- Stage 7 docs can begin after public semantics stabilize, but final wording waits for the actual implemented API/UI names.
- Blockers: a decision on the capability catalog/any-all requirement grammar and exact fit/aging rule before Stage 1 closes; a migration timestamp and availability of PostgreSQL for parity verification before Stage 2 closes.

## Explicitly out of scope for this plan

- Automatic hardware/model discovery or benchmark collection.
- Using task size to set concurrency or reject claims.
- Changing or renaming `work.max_parallel_builds`.
- Creating follow-up Axle subtasks before this spec and plan are reviewed.
