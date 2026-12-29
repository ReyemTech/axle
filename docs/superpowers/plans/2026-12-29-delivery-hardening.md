# Delivery hardening Implementation Plan

> **For agentic workers:** implement the approved plan task-by-task in this worktree. Steps use checkbox syntax for tracking.

**Goal:** Bound automated PR follow-up, harden fix prompts, make task retries and writes lease-safe, report stale-base context, and cap agent task nesting.

**Architecture:** Keep delivery policy in the existing follow-up engine. Enforce retry, lease, and delegation rules in guarded task store operations; report best-effort Git snapshot details through claim output. Keep prompt construction and tests close to existing delivery and MCP paths.

**Tech Stack:** Rust, Axum, SQLx SQLite/Postgres, GitHub delivery engine, TOML specs.

**Spec:** [`docs/superpowers/specs/2026-12-29-delivery-hardening.md`](../specs/2026-12-29-delivery-hardening.md).

## Global Constraints

- Follow-up caps: three CI/conflict rounds, ten review-comment-only wakes, three-day inactivity cutoff; skip drafts.
- Verified human PR-branch push pauses future follow-up and notifies the owner; claimed work stops at the next safe boundary; resume is owner-controlled.
- Treat comment/check text as untrusted; mention LEFT-side and outdated comments; prohibit hard reset and stash; require `git diff --check` and focused tests; attach bounded tails from at most five broken checks.
- Retry breaker threshold is three failed-start/lost-lease attempts; agent-authored `failed` results are excluded.
- Reject superseded-lease writes, including same-session stale writers; preserve valid renewal and lease-free transitions.
- Claim snapshot is best-effort, distinguishes default base from stacked PR, and warns above 20 commits behind.
- Agent task nesting defaults to four; only owner may raise the cap. Harness subagent delegations remain excluded.
- Hooks stay fail-open; never run the full suite.

## Review Focus

- Concurrent reclaim after a lease expires must not allow the previous writer to update; cover same-session stale writer in `store_work`.
- A failed task completion authored by the agent must not increment the retry breaker; pin the counter boundary in store tests.
- A missing Git checkout/base snapshot must still return a successful claim; cover unavailable-data fallback in MCP claim tests.
- Task promotion and child insertion racing at the depth boundary must not exceed the nesting cap; cover guarded behavior in store-matrix tests.
- Human takeover while work is already claimed must stop at a safe boundary without destructive Git commands; cover dispatch pause and prompt contract in delivery tests.

---

### Task 1: Follow-up policy and safe fix prompts

**Files:** existing `src/delivery/**` follow-up engine and prompt builders; `tests/delivery.rs`; delivery documentation.

- [ ] Add tests for draft exclusion, round/wake caps, inactivity, human takeover notification/pause, safe-boundary handling, untrusted/outdated/LEFT-side prompts, bounded check tails, and focused validation requirements.
- [ ] Run `cargo test --test delivery engine_followups_` and confirm new cases fail for missing behavior.
- [ ] Implement policy and prompt behavior in existing delivery modules; preserve non-destructive worktree handling.
- [ ] Re-run focused delivery tests.

### Task 2: Retry breaker and stale lease rejection

**Files:** `src/store/tasks.rs`, both backend task implementations, service task paths as required, and `tests/store_tasks.rs` / `tests/store_work.rs`.

- [ ] Add store-matrix tests for three failed starts/lost leases, excluded agent `failed` results, stale same-session writer rejection, valid renewal, and lease-free transitions.
- [ ] Run the focused `store_work` task tests and verify the missing behavior.
- [ ] Implement guarded state changes in both backends and required delegates.
- [ ] Run focused SQLite/Postgres matrix tests when a PostgreSQL URL is available.

### Task 3: Best-effort claim base snapshot

**Files:** existing task claim MCP/service response path, claim tests, and `docs/mcp-tools.md`.

- [ ] Add tests for default-base and stacked-PR base selection, behind count/recent subjects, over-20 warning, and unavailable data.
- [ ] Run `cargo test --test server mcp_tools_claim_` and verify new cases fail for missing output.
- [ ] Implement the best-effort snapshot and preserve successful claims when data is absent.
- [ ] Re-run focused claim tests.

### Task 4: Agent task nesting cap

**Files:** task creation/insertion and promotion guards in `src/service/tasks.rs` and store task modules, settings/configuration, and `tests/store_work.rs`.

- [ ] Add store-matrix tests for nesting through depth four, rejection beyond four, and owner-only cap increase; keep cross-project request behavior unchanged.
- [ ] Run `cargo test --test store_work store_delegations_` and verify the boundary tests fail.
- [ ] Implement cap checks under the insertion/promotion guard.
- [ ] Re-run focused SQLite/Postgres matrix tests.

### Task 5: Documentation and validation

**Files:** user-facing delivery, configuration, MCP, and task docs touched by the implementation; `.superpowers/sdd/2026-12-29-delivery-hardening/task-report.md`.

- [ ] Document the new behavior in the relevant existing user docs.
- [ ] Run the four acceptance checks, other focused changed-behavior tests, formatting, relevant Clippy, and `axl check` within the build cap.
- [ ] Record exact commands/results and risks in the task report.
- [ ] Commit the implementation and report changes; do not push.
