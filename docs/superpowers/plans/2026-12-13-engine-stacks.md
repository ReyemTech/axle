# Engine stacks: implementation plan

> **For agentic workers:** Steps use checkbox (`- [ ]`) syntax for tracking. Each phase is its
> own Axle subtask and PR, stacked on the previous one.

**Goal:** the delivery engine registers the base-branch chains of open PRs as GitHub stacks.

**Spec:** `docs/superpowers/specs/2026-12-13-engine-stacks-design.md`.

## Phase 1: plumbing (`axl-2fc79eb9`)

- [x] `src/delivery/github/stacks.rs`: paths, `StackPulls` body, `RemoteStack` response,
      `Unstacked`; unit tests on the live JSON shape.
- [x] `GithubClient::{stack_for_pr, create_stack, add_to_stack, unstack}` with `StackError`
      (404 / 400-422 / 403 / limits) and the write credential for writes.
- [x] `Forge::stacks` (default `None`); the GitHub adapter's paged list read
      (`delivery::engine::github::stacks`, `STACK_PAGES = 2`).
- [x] `PrSnapshot.stack: Option<StackView>` with `StackMembership`; in the snapshot JSON, no
      migration.
- [x] Observer: one list read per repository pass, `apply_stacks` / `carry_stack`; failures
      logged, never failing the item.
- [x] Stub fixtures (`fixtures::stack`, `fixtures::stacks::*`); `tests/github_stacks.rs`;
      observer tests in `tests/engine_observe.rs`.
- [x] Design doc and this plan; `docs/delivery.md` lists the new read.

## Phase 2: `stack_register` and `delivery.register_stacks`

- [ ] Setting `delivery.register_stacks` (`off`/`on`) in `src/settings.rs`, docs in
      `docs/configuration.md`.
- [ ] `ActionKind::{CreateStack, AddToStack, Unstack}` and the performer arms (write client).
- [ ] Rule `stack_register` (cases A–G of the spec), owned by the engine, registered in
      `owners.rs` and `registry.rs`.
- [ ] Error handling: `stacks_unavailable` per repository, `stack_invalid` not retried,
      `forbidden` shown on the engine page.
- [ ] Rule tests per case; executor test against the stub.
- [ ] Manual check on a scratch repository: create, add, unstack, the App permission needed,
      and a merged bottom member after `stack_retarget`.

## Phase 3: sibling ordering

- [ ] Detect siblings (two open PRs on one head) in the chain walk.
- [ ] Coordinator note with `options`, stored answer as an engine mark.
- [ ] Setting `delivery.stack_siblings` (`ask`/`skip`).
- [ ] Tests for the note, the stored order and the follow-up registration.

## Phase 4: shorter agent notes

- [ ] Restack, retarget and conflict notes shortened for PRs in an open GitHub stack.
- [ ] Note tests pinned to the new text; `docs/delivery.md` updated.
