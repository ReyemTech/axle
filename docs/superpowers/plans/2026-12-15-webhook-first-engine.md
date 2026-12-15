# Webhook-first delivery engine Implementation Plan

> **For agentic workers:** implement each step in its own task worktree, stacked on the
> previous step's branch, and follow the approved Axle plan (parent `axl-c0523b73`).

**Goal:** GitHub webhook payloads patch stored PR snapshots directly, without an API read;
rules declare which snapshot fields they need, and a stale field triggers a read.

**Architecture:** The GitHub parser emits neutral `PrFact`s beside today's hints. The webhook
handler (`apply_in_scope`) applies them with a pure `patch::apply` after the delivery claim
and writes back with a compare-and-swap on `pr_snapshots.revision`. Freshness per `SnapField`
lives in the snapshot JSON; `Rule::needs()` and a gate in `decide()` turn a stale field into a
prioritised read.

**Spec:** [`docs/superpowers/specs/2026-12-15-webhook-first-engine-design.md`](../specs/2026-12-15-webhook-first-engine-design.md).

## Step 1: groundwork, no behaviour change (`axl-d6c91c32`)

- [x] Spec and plan.
- [x] `ChangeRequest.updated_at` from GraphQL `updatedAt`; `Review.id` (node id, requested in
  the query).
- [x] `SnapField` and `FieldSet` (bitset, `ALL`, iterator, serde) in `engine::model`.
- [x] Snapshot JSON: `fresh`, `stale`, `patches` (at most 20), `patched_at`, all defaulted;
  `fresh_at()` falls back to `read_from()` (`taken_at` on an old snapshot); a full read
  stamps every field with its `read_started_at`.
- [x] Migration `202612150516_pr_snapshots_revision` (both backends); the full-read upsert
  bumps `revision`; `StoredSnapshot.revision`.
- [x] `Store::replace_pr_snapshot(write, expected_revision)`: trait, both backends, delegates,
  `metered.rs`, `pausing_store.rs`.
- [x] Tests: `store_matrix!` (one winner of two replaces, a stale revision refused, the
  upsert's `taken_at` guard and revision bump); unit tests for `updated_at`, old-snapshot
  freshness and `FieldSet` serde.

## Step 2: needs and gate

- [ ] `Rule::needs() -> FieldSet`, default `ALL`.
- [ ] The gate in `decide()`: a needed field in `stale` (or past the rule's freshness bound)
  records a skip and queues a read with priority.
- [ ] `auto_merge` acts only on a snapshot with no patch since its full read.
- [ ] Narrow `needs()` for the rules proven not to need a field; tests per rule.

## Step 3: priority and source

- [ ] Work priority (manual, rule, webhook, reconcile) and origin on `engine_work`.
- [ ] Budget classes: 75 % of the engine's share reserved for reconcile and secondary reads.
- [ ] Each Activity line shows its source: webhook event, GraphQL, REST, REST 304, reconcile,
  rule or manual. Docs: `docs/engine.md`, `docs/web-ui.md`.

## Step 4: `pull_request` patching

- [ ] `PrFact` and the parser's facts for `pull_request` actions (opened, closed, merged,
  reopened, edited, ready/draft, synchronize, base change).
- [ ] `patch::apply` with the ordering guard (`updated_at`, head scope, merged terminal).
- [ ] `apply_in_scope`: apply after the claim, `replace_pr_snapshot` with up to three
  retries, then the hint as today; project and run the rules for the PR.
- [ ] The observer re-applies patches received after a full read started.
- [ ] Docs: `docs/delivery.md` (Webhooks).

## Step 5: check, review and merge-group patching

- [ ] Facts for `check_run`, `check_suite`, `status`, `pull_request_review`, `merge_group`.
- [ ] `engine_drift` table (scoped, both backends, `PURGE_ORDER`), written by full reads;
  shown on the Engine page.

## Step 6: ETags

- [ ] In-memory LRU of REST ETags per URL and credential; `If-None-Match`; a 304 reuses the
  cached body and is not charged to the budget.
- [ ] The `rest 304` source on Activity lines.
