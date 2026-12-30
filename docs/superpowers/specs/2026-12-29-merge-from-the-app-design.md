# Merge from the app: design

Task `axl-6c20145f`, plan v2 (option C, one PR), approved 2026-12-29.

## Goal

The owner keeps a project moving from the phone: mergeable PRs show on Needs you with a Merge
button, a whole ready stack is one card with one button, and a device can merge through the
operator API. Web and app show the same card.

## Decisions

- **Pressing Merge writes engine marks; auto-merge's rule merges.** One `owner_merge` mark
  per PR of the run (`delivery::engine::owner_merge`): `{intent, run, scope, at, via}`. No
  new table, no migration. A PR with a current mark passes auto-merge's gate 1 (off, shadow,
  paused, pause mark), gate 6 (risk) and gate 7 (release PR). Every other gate stays, so the
  owner's merge is held to the same evidence: delivering task, clean review, green CI on the
  pinned head, main not red, GitHub's merge state.
- **One press approves and merges** a high-risk run (option A); the web confirm dialog names
  the paths, the API needs `approve_high_risk`.
- **The ready bottom part of a stack gets the card** (option C): "2 of 4 ready", **Merge 2
  PRs**. A run takes only the PRs ready when pressed: the bottom's decision truncates its run
  at the first PR without a current mark.
- **Stopping** reuses the approval scope rule: a push beyond the scope lapses the mark; the
  gate then fails with "PR #n changed since your merge request: …", the run stops and the card
  comes back. A queue removal at the head and a failed merge stop it too.
- **Audit**: `merged_from_ui` / `queued_from_ui` events under `HUMAN_VIA` (the mark's `via`),
  the owner's PR comment and note, no `auto-merged` label. The merge action's detail carries
  `owner: true`; `delivery_merges`' who-merged query reads such an action as a UI merge, so
  `auto_merged` stays false.
- **Idempotency** for the device route reuses the operator request ledger
  (`operator_task_dispatches`), with a `{"merge": …}` payload; a retry answers the same
  `MergeAccepted` from the marks carrying its `intent`.
- **Readiness** is read from the engine's snapshots (`service::delivery::owner_merge`), not
  the PR rows, so the card agrees with what the gates read. The reviewer's clean round is
  left to the engine: a run waiting on it shows `merging` with the engine's reason on the
  task page.

## Surfaces

- `service::delivery::owner_merge`: `merge_stacks`, `merge_status`, `start_owner_merge`,
  `cancel_owner_merge`, `approve_owner_merge`.
- Needs you `ready-to-merge` (Decision), keyed `ready-to-merge:<bottom task>`; fingerprint
  over the state, the ready count, each ready PR's number, head and risk, and the reasons.
- `GET/POST /v1/operator/tasks/{id}/merge`, `…/merge/approve`, `…/merge/cancel`; 409
  `card_changed`, `not_ready`, `approval_required`, `merge_unavailable`,
  `merge_in_progress`, `request_id_reused`. `NeedView.merge` (additive).
- `POST /ui/needs/merge` (CSRF; htmx answers "Merging 1 of 2" with Cancel),
  `POST /ui/tasks/{id}/merge/cancel`, the task page's **Your merge request**.

## Not in scope

Reassigning a task, stacks across projects (one card per project), a device-only merge
switch.
