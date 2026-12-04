# Needs you, step 1: stacked merges and the merged-to-default rule — implementation plan

> Step 1 of 4 of `docs/superpowers/specs/2026-12-04-needs-you-triage-design.md`
> (task axl-c99065e5). Stacked on PR #159 (`feat/axl-a48b951d-delivery-state`).

**Goal:** A PR merged into the repo's default branch, or into its stack parent's head branch,
is never a stall. A child merged into its parent's branch follows the parent: it reaches
Merged when the root of its chain merges into the default branch, and becomes "PR closed
unmerged" when a PR of the chain closes unmerged. "Merged elsewhere" stays for a merge into
an unrelated branch.

**Architecture:** One pure rule, `landing(pr, known)`, says where a merged PR's commits went
(default branch, following an open parent, a chain that closed, or elsewhere). It reads the
PR's own `default_branch` (a new `task_prs` column the snapshot already carries) and a set of
known PR rows; an async loader fills that set by walking parents (the recorded
`stacked_on_*`, else a PR of the repo whose head branch is the child's base). `stall()`,
the card builder, the task page, the board chip and the poller's stage move all use it.

**Builder's call (spec "Left to the builder"):** the start-time and Stalled questions belong
to step 2; nothing here.

## Tasks (tests first in each)

### 1. Store: remember the default branch; find PRs by branch

- Test (`store_matrix!`, `tests/store_pr_stacks.rs`): a snapshot with `default_branch`
  stores it on the row, and a later snapshot without one keeps it; `prs_by_branch(repo,
  branch, side)` returns the repo's PRs whose head (parents) or base (children) is that
  branch, across tasks.
- Migration `YYYYMMDDHHMM_pr_default_branch.sql` (SQLite and Postgres): `task_prs.default_branch`.
- `TaskPr::default_branch`; `update_pr_snapshot` writes it with `COALESCE`; new
  `Store::prs_by_branch` in both backends, metered store and pausing store.

### 2. The landing rule (unit tests in `src/service/delivery/landing.rs`)

- Tests: merged into default → `Default`; into an open parent's head → `Follows(parent)`;
  chain of three whose root merged into default → `Default` with the root's merge commit;
  a closed PR in the chain → `ParentClosed`; parent merged before the child → `Elsewhere`;
  unrelated branch → `Elsewhere`; a cycle ends.
- `stall(pr, stage, &landing)`: `Default` and `Follows` are no stall; `ParentClosed` is a
  "PR closed unmerged" stall; `Elsewhere(b)` is `MergedInto(b)`.

### 3. Poller: keep the stack record; follow the parent to Merged

- Tests (`tests/github_stacked_merges.rs`, scripted GitHub stub): a child merged into its
  parent's branch keeps `stacked_on_*` and stays at In PR; the parent's merge into `main`
  moves the child to Merged with the parent's merge commit; a chain of three moves both
  descendants; a parent closed unmerged leaves the child at In PR with a closed stall; a
  merge into an unrelated branch stays "merged elsewhere".
- `sync_stack_parents` no longer clears the parent of a merged child.
- `apply_pr`: when no PR of the stack merged into the default branch directly, a merged PR
  whose landing is `Default` moves the task to Merged (and auto-completes as usual); after any
  merge into the default branch, the tasks whose merged PRs follow it are settled the same way,
  walking down the chain.

### 4. UI: no card; a note instead

- Test (`tests/ui/delivery.rs` or the Needs you area module): the Needs you strip shows no
  card for a child merged into its parent's branch nor for a PR merged into the default
  branch with the stage still at In PR; an unrelated branch still shows "Merged elsewhere".
- `delivery_needs`, the task page and the board chip load landings; the task page shows
  "Merged into #N's branch; follows #N."; the card chip shows `follows #N`.

### 5. Docs

- `docs/delivery.md` (What it does, Stacked pull requests), `docs/web-ui.md` (cards and chips).

### 6. Verify

- Targeted tests, `cargo fmt --check`, `cargo clippy --all-targets --features pg-tests -- -D
  warnings`, Postgres run of the store tests.
