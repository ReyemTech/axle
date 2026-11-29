# Claimable tasks in `fetch_inbox` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `fetch_inbox` also returns the tasks the caller could claim in its home project, so
an agent can decide whether to pick one up. Task `axl-add43c2f`, stacked on #48.

## Decisions

1. **Which tasks:** exactly the set `task_claim next` picks from. That is open tasks, plus
   claimed or planning tasks whose lease expired, in the caller's home project, that pass
   the harness and host eligibility. Each backend's candidate `WHERE` becomes one
   `claimable!()` macro, used by both `claim_next_task` and the new `claimable_tasks`, so
   the two can't drift. The abandoned claims are included because `claim_next` hands
   them out.
2. **Order and cap:** `ORDER BY created_at, id` (the same as `claim_next`), at most 5, plus
   `available_total`. The total comes from `COUNT(*) OVER ()` in the same statement, so the
   page and the count agree.
3. **Fields:** `id`, `short_id`, `title` (framed with `Labels::task_title`, like every other
   peer-written title), `created_at`, `requires_plan`, `parent`.
4. **Shape:** a separate `available_tasks` array and an `available_total` number, next to
   `messages`.
5. **No side effects:** the store method is a plain read on a pooled connection. It takes no
   write lock, no `FOR UPDATE`, and records no events or wakes.
6. **Filters:** with `task` set the caller is reading one thread, so both fields are left
   out. `project` and `importance` filter messages only and leave the list unchanged.
   A caller without a home project gets an empty list and a total of 0.
7. **`/v1`:** the only inbox endpoint is `GET /v1/inbox/summary`, which hooks read as a bare
   JSON array of message previews. Changing that shape would break hooks already installed,
   and hooks never claim work, so it is unchanged. The logic lives in the service
   (`TaskService::claimable`), so a `/v1` caller can be added later without new rules.

## Tasks

- [x] Store: `Claimable` in `store/tasks.rs`; `Store::claimable_tasks` in `store/mod.rs`; the
  bodies in `sqlite/tasks.rs` and `postgres/tasks.rs` with a shared `claimable!()` per
  backend; delegates in both `mod.rs`; `tests/common/pausing_store.rs`.
- [x] `store_matrix!` tests (`tests/store_claimable.rs`) covering:
  - eligibility, other projects and age order;
  - the cap against the total;
  - listing claims nothing;
  - an expired claim coming back;
  - an empty project and a caller without a home project.
- [x] Service: `TaskService::claimable(caller, project, limit)`.
- [x] MCP: `fetch_inbox` adds the two fields, and the tool description says so. Test in
  `tests/mcp_tools.rs` covering:
  - the cap, order and framing;
  - the exact field set;
  - no side effects;
  - the filter rules;
  - eligibility.
- [x] Docs: `docs/mcp-tools.md`.
- [x] fmt, clippy, the full Postgres suite; PR on top of #48, `gh stack link`, `@codex review`.
