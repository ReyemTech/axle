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

## Phase 2: `stack_register` and `delivery.register_stacks` (`axl-b64a6c80`)

- [x] Setting `delivery.register_stacks` (bool, default on, per project, enforced) in
      `src/settings.rs`, docs in `docs/web-ui.md` (settings) and `docs/configuration.md`.
- [x] `ActionKind::{CreateStack, AddToStack, Unstack, NoteStackCommand}` and the performer
      arms (`DeliveryService::engine_stack`, which reads the stacks again before each write).
- [x] Rule `stack_register` (cases 1–5 of the coordinator's brief, the spec's A–G), owned by
      the engine, registered in `owners.rs` and `registry.rs`; `RuleContext::siblings`.
- [x] Error handling: `forbidden` posts one note naming Pull requests: write and is retried;
      `stack_invalid` and `stacks_unavailable` are not retried.
- [x] Rule tests per case (siblings, unread state, the `stack_retarget` interplay); effect
      tests against the stub (create, idempotent re-run, unstack, add, no credential, 403).
- [ ] Manual check on a scratch repository: add, unstack, the App permission needed, and a
      merged bottom member after `stack_retarget`.

## Phase 3: sibling ordering

- [x] Detect siblings (two open PRs on one head) in the chain walk.
- [x] Coordinator note with `options`, stored answer as an engine mark. (Owner's v2 plan: an
      ordering subtask routed to the coordinator, answered by quick reply in its thread; the
      engine mark links the set to it. Rule `stack_order`.)
- [x] ~~Setting `delivery.stack_siblings` (`ask`/`skip`).~~ Dropped in v2: `delivery.register_stacks`
      switches it off.
- [x] Tests for the note, the stored order and the follow-up registration
      (`tests/engine_stack_order.rs`).

## Phase 4: shorter agent notes

- [ ] Restack, retarget and conflict notes shortened for PRs in an open GitHub stack.
- [ ] Note tests pinned to the new text; `docs/delivery.md` updated.
