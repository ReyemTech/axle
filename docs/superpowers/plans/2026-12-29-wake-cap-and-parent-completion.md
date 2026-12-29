# Wake Claim Cap and Parent Completion Implementation Plan

> **For agentic workers:** use the approved Axle plan as the binding requirements. Work task-by-task with TDD; do not dispatch subagents.

**Goal:** Exempt only idle coordinator parents from the session build cap, and let an explicitly completed parent use current, verified child push/check evidence without inventing a parent push.

**Architecture:** The final cap decision remains in each store's guarded reservation operation. Service reporting and autonomy selection use the same policy. Parent completion resolves direct-child evidence in the service and rechecks status, pushed heads, and check-event identities in the store transaction.

**Tech Stack:** Rust, SQLx, SQLite and PostgreSQL, Cargo integration tests, Axle task/check APIs.

**Spec:** `docs/superpowers/specs/2026-12-29-wake-cap-and-parent-completion.md`

## Global Constraints

- A claimed parent with an unfinished child is excluded only if it has no active delegation and no push strictly newer than `now - 15 minutes`; idle leaves still count.
- Preserve existing offered-task parent and grandparent exceptions, project scope, machine-load limits, and delegation/subagent caps.
- Final reservation authorization is atomic in both store backends.
- Parent completion without a parent push requires closed direct-child work and a clean, current result for every approved parent spec at an authoritative child head.
- Reject missing, stale, dirty, failed, timed-out, xpass, and empty-selection evidence.
- Preserve parent-push precedence and existing leaf/automatic completion behavior. Never synthesize a parent push.
- Recheck child membership, closure, authoritative heads, and latest checks at completion commit time in both backends.
- Use only focused tests; do not run the full Cargo test suite.

## Review Focus

- A child is added, reopened, or pushed while parent completion is being checked; the completion transaction must reject stale evidence.
- A cancelled child, a child with a dirty or empty check, or a check from a non-current head must not satisfy a parent spec.
- Active delegations and exact cutoff timestamps must preserve cap behavior consistently across reservation, diagnostics, and autonomy pickup.
- SQLite and PostgreSQL must enforce the same cap and completion rules.
- Lease-free completion and existing automatic parent completion must remain unchanged.

---

### Task 1: Idle coordinator parent cap policy

**Files:**
- Modify: `src/store/{sqlite,postgres}/wake_queue.rs`
- Modify: `src/service/wake/{mod.rs,not_routed.rs}` and `src/service/autonomy/mod.rs`
- Modify: shared store interfaces only if one batched count is required
- Test: store reservation matrix, wake router, autonomy pickup

- [ ] Add failing matrix tests for idle and active coordinator parents, idle leaves, offered ancestors, expired leases, and the exact 15-minute cutoff.
- [ ] Implement the selected count policy with the guarded reservation in both backends as final authority.
- [ ] Make diagnostics and autonomy pickup/chain counts agree while preserving other capacity gates.
- [ ] Run focused store, wake-router and autonomy tests.

### Task 2: Parent completion from child evidence

**Files:**
- Modify: `src/service/{tasks,specs}.rs`
- Modify: `src/store/delivery.rs` and both backend `delivery.rs` files
- Modify: auto-complete request construction only if required to preserve existing behavior
- Test: MCP task completion and store delivery/auto-completion matrix

- [ ] Add failing tests for current child evidence, stale/missing/dirty/failing checks, closed-child requirements, parent-push precedence, and leaf behavior.
- [ ] Resolve direct-child evidence for each approved parent spec without fabricating a parent push.
- [ ] Carry child identities, current heads, and check-event identities into guarded completion; recheck them transactionally in both stores.
- [ ] Run focused targets `cargo test --test server mcp_tools::parent_completion_`, `cargo test --test store_ship store_delivery::parent_completion_`, and `cargo test --test store_work store_auto_complete::`; repeat affected store matrices with PostgreSQL configured.

### Task 3: Docs and final focused verification

**Files:**
- Modify: `docs/delivery.md`, `docs/mcp-tools.md`
- [ ] Document the cap and evidence-backed parent-completion behavior.
- [ ] Run `cargo fmt --check`, focused Clippy for touched targets if available, and `axl check`.
- [ ] Remove `expect = "fail"` from `.axle/specs/axl-e2dc89f4.toml` only after each acceptance check passes.
