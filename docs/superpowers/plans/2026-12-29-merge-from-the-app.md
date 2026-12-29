# Merge from the app: implementation plan

**Goal:** the design in
[`../specs/2026-12-29-merge-from-the-app-design.md`](../specs/2026-12-29-merge-from-the-app-design.md),
in one PR. Specs: `.axle/specs/axl-6c20145f.toml`.

## Steps

1. **Engine.** `delivery/engine/owner_merge.rs` (the mark and its judgement over the
   approval scope rule). `decide/auto_merge.rs`: a current mark passes gates 1, 6 and 7, a
   lapsed one is the reason the PR stops; the bottom's run is truncated to the marked PRs;
   the action key gets `:owner:<intent>`; `MergePr`, `MergeStack` and `RecordAutoMerge`
   carry `owner`. `rules.rs` reads the auto-merge context for a marked PR while auto-merge is
   off.
2. **Executor and audit.** `service/delivery/auto_merge.rs`: `owner` on the request; a cancel
   after the decision sends nothing; the owner's comment, note and `merged_from_ui` /
   `queued_from_ui` event under `HUMAN_VIA`; no `auto-merged` label. `delivery_merges`
   (both backends): an action with `owner: true` is a UI merge.
3. **Service.** `service/delivery/owner_merge.rs`: stacks, readiness from snapshots,
   status (ready, not ready, merging, stopped, merged, unavailable), start, cancel, approve.
4. **Operator API.** Routes in the `op!` table (and OpenAPI), views, handlers with the
   ledger idempotency and the 409 codes; `NeedView.merge`.
5. **Web.** The `ready-to-merge` card (`ui/needs.rs`, `_need_card.html`), `ui/owner_merge.rs`
   (`/ui/needs/merge`, cancel), the task page's progress.
6. **Tests.** `tests/engine_owner_merge.rs` (delivery), `tests/http_operator_merge.rs`
   (server), `tests/ui/needs.rs` `ready_to_merge_*`, plus the operator route lists.
7. **Docs.** `operator-api.md`, `operator-api-threat-model.md`, `delivery.md`, `web-ui.md`.
