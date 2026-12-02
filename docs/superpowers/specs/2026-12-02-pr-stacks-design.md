# PR stacks: follow every PR of a task, and treat stacked PRs as a stack

Tasks `axl-bb97bc56` (multi-PR tasks) and `axl-bcacfd24` (stacked PRs), one design. Written
against `origin/main` at `654c6a42` (2026-12-02).

## Problem

**What happened (2026-12-01/02).**

- The autonomy task (`axl-19bc3bff`) shipped as five stacked PRs, #97 → #99 → #103 → #106 →
  #109; the handoff task (`axl-48d509df`) as #96 → #101 → #104 → #107 → #108. Each task linked
  only PR 1.
- `delivery.auto_complete` moved each task to `delivering` once PR 1 was clean and green, and
  then followed PR 1 to merged. PRs 2–5 were never polled.
- Codex left a P2 on #109 at 05:07Z. Nobody was woken.
- Stacked children got the generic conflict alert ("Your PR #87 conflicts with
  `feat/axl-…`; rebase onto it") after their parent was rebased, once per child.
- After a parent merged, its children kept targeting the merged branch. The repo now
  auto-deletes head branches, so GitHub retargets them; a repo without that setting does not.
- `gh stack rebase` sometimes replayed main's commits after a root rebase. Agents fell back to
  `git rebase --onto <rebased parent> <old parent tip>`.

**Why, in the code.**

- `task_prs.task_id` is the PRIMARY KEY (`migrations/*/0012_delivery.sql`): a task holds one
  PR. `task_update { pr }` "replaces the link until the task is merged"
  (`src/mcp/tools.rs`, `LinkOutcome::Relinked`).
- `link_fallback` (branch or title carries the short id) only considers tasks with no PR
  (`LinkPrRequest.replace = false` → `HasLink`).
- `track_conflict` (`src/service/delivery/conflict.rs`) knows nothing of stacks: one wake per
  PR per head SHA, always with "rebase onto it".
- The auto-complete verdict (`src/service/delivery/auto_complete.rs`) and the Merged stage
  look at the one linked PR.
- Nothing in Axle edits a PR's base.

## Goals

1. A task holds **every PR it opens**, ordered as a stack.
2. The poller follows each of them; review, CI-failing and conflict wakes go to the task
   owner and **name the PR**.
3. Auto-complete moves a task to `delivering` only when **every** linked PR is review-clean
   and green, or merged. Merged, Released and Deployed follow the **last** PR to merge.
4. Stacks are detected, inside one task and across tasks: restack advice instead of rebase
   advice, **one** wake per parent force-push, and a retarget on parent merge when GitHub did
   not do it.
5. Agent instructions say how to work a stack.
6. The task page lists the stack; the card says "PR 3 of 5".
7. (Owner addendum, 2026-12-02.) Open PRs with no task are seen: auto-linked by short id,
   listed as **Untracked PRs** when they fail, and optionally adopted as tasks.

Non-goals: merging a stack from Axle (Merge PR stays per PR); rewriting a branch ourselves
(Axle never pushes); GitLab or other forges.

## Decision 1: an ordered stack on the task, not one subtask per PR

| | A. Stack on the task (`task_prs` holds N rows) | B. One auto-created subtask per PR |
|---|---|---|
| Matches how the work is done | Yes: one agent, one plan, one branch chain | No: subtasks nobody planned or claimed |
| Plan gate | Unchanged | Each auto subtask inherits or skips `requires_plan`; today subtasks of an approved task already need their own plan (bug `axl-bbb8a6c9`) |
| Board | One card, "PR 3 of 5" | Five more cards per feature, created by a robot |
| Wakes | All go to the task owner | Each subtask needs an owner; auto-claim on behalf of an agent is new and odd |
| Auto-complete | One rule over N PRs | Per subtask, then parent roll-up; works today, but the parent's own PR rule still needs the "all children" check |
| Store change | `task_prs` loses its one-row key (migration) | None for PRs; new auto-create path, owner assignment, dedupe |
| Plans that already split PRs into subtasks (Handoff 1..5) | Still work: each subtask links its own PR, and cross-task stack detection (Decision 3) relates them | Same |

**Recommendation: A.** A task's PRs are rows of `task_prs`, ordered by their base chain.
Teams that want a subtask per PR keep doing it by hand, and Decision 3 still treats those PRs
as a stack.

## Store

### Migration `202612020551_pr_stacks.sql` (sqlite and postgres, same name)

`task_prs`:

- **Key.** Drop the primary key on `task_id`. New key: `PRIMARY KEY (task_id, url)`; `url`
  stays globally `UNIQUE`, as do `(repo, number)`. So one PR still belongs to one task.
  - SQLite: rebuild (`task_prs_new`, copy, drop, rename, recreate the three indexes, plus
    `task_prs_task ON task_prs (task_id)`). Nothing references `task_prs`, so the rebuild can
    run inside sqlx's transaction (no `-- no-transaction`).
    `review_findings` keys on `(task_id, comment_id)` and already carries `number`: no change.
  - Postgres: `ALTER TABLE task_prs DROP CONSTRAINT task_prs_pkey, ADD PRIMARY KEY (task_id,
    url)` and the new index.
- **New columns.**
  - `linked_at TEXT NOT NULL` (backfilled from `checked_at`, else the task's `updated_at`):
    the tiebreak for stack order.
  - `stacked_on_task TEXT REFERENCES tasks(id)` and `stacked_on_number INTEGER`: the parent
    PR when this PR's base is **another task's** PR head (Decision 3). Written by the poller;
    `NULL` when not stacked or stacked inside its own task.
  - `restack_sha TEXT`: the parent head SHA this PR was last told to restack onto (the
    one-wake rule).

New table `untracked_prs` (Decision 5):

```sql
CREATE TABLE untracked_prs (
    project_id    TEXT NOT NULL REFERENCES projects(id),
    repo          TEXT NOT NULL,
    number        INTEGER NOT NULL,
    url           TEXT NOT NULL,
    title         TEXT NOT NULL,
    author        TEXT NOT NULL,
    is_bot        INTEGER NOT NULL DEFAULT 0,
    head_ref      TEXT NOT NULL,
    base_ref      TEXT NOT NULL,
    head_sha      TEXT NOT NULL,
    trouble       TEXT NOT NULL DEFAULT '[]',   -- JSON: "ci_failing", "conflict", "findings"
    first_seen_at TEXT NOT NULL,
    last_seen_at  TEXT NOT NULL,
    dismissed_at  TEXT,                       -- hidden by the human, until the head moves
    adopted_task  TEXT REFERENCES tasks(id),  -- set when a task was created for it
    PRIMARY KEY (repo, number)
);
CREATE INDEX untracked_prs_project ON untracked_prs (project_id);
```

Rows are not deleted while the PR is open (append-only spirit: "dismiss" hides); a closed or
merged untracked PR's row is deleted, since nothing points at it.

Every shipped migration stays untouched. The migration depends on no pending parallel
migration.

### Stack order (pure, `src/store/delivery.rs`)

`fn stack_order(prs: &[TaskPr]) -> Vec<TaskPr>`: the root is the PR whose `base_ref` is not
the `head_ref` of a sibling; each next PR is the one whose `base_ref` is the previous one's
`head_ref`. Ties and PRs off the chain (two independent PRs, a fork) follow by `linked_at`.
Positions are computed, never stored, so a retarget or a relink needs no renumbering.
`TaskPr` gains `position: u32` and `of: u32` filled by this function on every read.

### Store methods (trait in `mod.rs`, bodies in `{sqlite,postgres}/delivery.rs`)

| Method | Change |
|---|---|
| `link_pr` | Adds a PR to the task's stack. `LinkOutcome::Relinked` goes away for agent and human links; `Linked { task, position, of }` reports where it landed. `TakenBy`, `AlreadyMerged`, `Closed` keep their meaning. `replace = false` (fallback) now means "only if this PR is not linked anywhere", not "only if the task has none". |
| `unlink_pr(task, url)` | Removes one PR (human, or creator/owner via `task_update { unlink_pr }`). |
| `task_pr(task)` | Kept for callers that want one: returns the **last open** PR of the stack, else the last merged. |
| `task_prs(tasks)` | Returns every row, stack-ordered per task. |
| `set_pr_stack_parent(url, task, number)` / `clear_…` | Poller writes Decision 3's cross-task parent. |
| `claim_restack(url, parent_sha) -> bool` | Guarded `UPDATE … SET restack_sha = ? WHERE url = ? AND restack_sha IS NOT ?`: the single winner sends the wake. |
| `upsert_untracked_pr`, `untracked_prs(project)`, `dismiss_untracked_pr`, `adopt_untracked_pr` | Decision 5. `adopt` is one transaction: create the task, link the PR (`linked_by = 'adopted'`, a new `CHECK` value), set `adopted_task`. |

`linked_by` gains `'adopted'` (part of the rebuild; Postgres alters the check).

`delivery_in_flight` returns one `InFlight` per **PR**, not per task, so the poller's budget
counts PRs.

The archive move (`src/store/archive.rs`, `archive/merge.rs`) and `axl move` read and write
`task_prs` with the old key; they move every row and carry the new columns.

## Following every PR (goal 2)

- The poller already reads per PR (`apply_pr`, `apply_ci`, `apply_reviews`,
  `apply_finding_reads`, `record_pr_paths`); their cursors (`review_cursor`,
  `review_comment_cursor`, `review_rounds`) live on the `task_prs` row, so they are per PR
  once the key allows N rows. The change is that every `InFlight` PR is planned, not one per
  task.
- **Every wake and thread note names the PR**, with its place in the stack when there is more
  than one: "PR #109 (5 of 5) has a new P2 from codex: …". The wake trigger payload gets
  `pr_number`. Today's texts already say "PR #n"; the addition is "(k of N)".
- Wakes go to the task owner, as today. A wake for a task that is `delivering` follows the
  existing reverse rule (below).
- **Budget.** N PRs cost N × today's per-PR reads. The planner keeps `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`
  and orders work: open PRs with moved heads first, then reviewed-but-unclean, then the rest;
  what does not fit waits for the next cycle (the existing follow-up `axl-1b01d1dd` covers
  paged work across cycles; this design does not depend on it).

## Auto-complete and stages (goal 3)

The per-PR `Verdict` stays pure and unchanged. A new pure task-level rule in
`auto_complete.rs`:

```rust
/// Each linked PR: merged, closed (ignored), or open with its verdict and CI word.
pub fn stack_verdict(prs: &[(TaskPr, Option<Verdict>)]) -> StackVerdict
// Clean     — at least one PR is open or merged, every open PR is clean on its head with CI
//             passing, and no open PR is a draft
// Merged    — every PR that is not closed-unmerged is merged (and there is at least one)
// Pending   — anything else; carries the first PR that blocks it, for the status line
```

- `claimed` → `delivering` (complete): only on `Clean` or `Merged`. A verdict read covers
  only some PRs in a cycle (budget): the rule treats an unread open PR as `Pending`.
- `delivering` → `claimed` (reverse): a new unresolved, not-outdated thread on **any** open
  PR, as today per PR.
- **Merged stage**: recorded when `stack_verdict` is `Merged`, with the **last** merged PR's
  `merge_commit_sha` as the signal detail. Released and Deployed already follow that SHA, so
  they follow the last PR. A closed-unmerged PR (superseded) is ignored; a task whose PRs are
  all closed-unmerged does not reach Merged.
- `complete_on_merge` (blocked or claimed task completes on merge) waits for the whole stack.
- `stall()` runs per open PR; the task's stall is the first stalled PR's, named.

## Stacks (goal 4)

### Detection

Per repo, each cycle, from data the poller already holds (the open-PR list and the
`InFlight` rows; no extra request):

- **In-task stack:** a PR whose `base_ref` is the `head_ref` of a sibling PR in the same task.
  Derived by `stack_order`; nothing stored.
- **Cross-task stack:** a PR whose `base_ref` is the `head_ref` of an **open** PR linked to
  another **live** task (not `done`/`cancelled`) in the same repo. Stored as
  `stacked_on_task` / `stacked_on_number`; cleared when the base changes. The parent task's
  page lists its stacked children by reading the reverse.

A PR whose base is the repo's default branch is a root.

### Conflict notices on a stacked child

`track_conflict` takes the stack parent (in-task sibling or cross-task parent), when there is
one, and words the note:

> Your PR #109 (5 of 5) conflicts with its parent `feat/axl-19bc3bff-autonomy-pickup` (#106).
> It is stacked: restack, do not rebase onto main. `gh stack rebase`, or
> `git rebase --onto origin/<parent> <old parent tip>` (the old tip is `abc1234`, the commit
> this branch was built on), then `git push --force-with-lease`. Your parent PR is still open;
> never rebase this branch onto `main` until it merges.

The old parent tip is the parent head SHA Axle last saw before the force-push (the parent
row's previous `head_sha`, kept in the `pr_conflict`/restack event), so the `--onto` command
can be pasted. A child of a root conflicting with `main` gets today's advice.

### One wake per parent force-push

When a parent PR's head changes and the parent was rewritten (the new head is not a
descendant of the old: read with the existing compare endpoint, one request, only when the
parent has children), Axle:

1. picks the stack's **top** PR (the last descendant) and its owner;
2. `claim_restack(top.url, parent.new_head)`; only the winner continues;
3. posts one note to the top task's thread listing the chain ("restack #106 → #109 onto the
   new #103 `def5678`") with the commands above, and sends one `WakeTrigger::Restack` wake;
4. suppresses the per-child `PrConflict` wakes for children whose parent head equals the
   claimed `restack_sha` (the conflict is still recorded in history, not woken).

For an in-task stack the top owner is the task owner. For a cross-task stack the wake goes to
the top PR's task owner, and the parent task's thread gets a one-line FYI.

### Parent merges: retarget

When a parent PR reaches merged and a child's `base_ref` is still the parent's head:

- GitHub has usually retargeted it already (repo `delete_branch_on_merge`). The next read
  shows the new base; Axle notes "PR #99 now targets `main`" and does nothing else.
- If, on the first read after the merge, the child still targets the merged branch, Axle
  sends `PATCH /repos/{o}/{r}/pulls/{n}` `{ "base": "<parent's base>" }` through the GitHub
  source (`GithubClient::retarget`, write token, same credential path as Merge PR). Guarded
  by setting `delivery.retarget_stacked` (bool, default true). Without a write token or with
  the setting off, the owner is told the command instead:
  `gh pr edit 99 --base main`.
- After a **squash** or **rebase** merge (the parent's `merge_commit_sha` has one parent and
  is not the parent's head), the child carries the parent's original commits: the note says
  "restack onto main: `gh stack rebase`, or `git rebase --onto origin/main <old parent tip>`".
  After a merge commit, no rebase is needed and the note says so.

## Agent instructions (goal 5)

`src/install/instructions.md` (the Axle block written into CLAUDE.md / AGENTS.md), the
`axle` skill, `whoami` hints and `overlap_note` (`src/store/reservations.rs`) gain:

- Report **every** PR you open for a task with `task_update { id, pr }`; each one is added to
  the task's stack. Close a superseded PR rather than relinking.
- A PR whose base is another PR's branch is **stacked**. Restack it (`gh stack rebase`, or
  `git rebase --onto origin/<parent> <old parent tip>` when `gh stack` replays main's
  commits); never rebase a stacked PR onto main while its parent is open.
- After the parent merges, Axle or GitHub retargets your PR; restack onto main only when the
  note says the parent was squash-merged.

`task_update`'s `pr` doc changes from "replaces the link" to "adds this PR to the task's
stack". New optional `unlink_pr: "<url>"`.

## UI (goal 6)

- **Task page:** the delivery panel becomes a stack list, one row per PR in stack order:
  "1 of 5 · #97 · merged", "5 of 5 · #109 · open · CI failing · 1 P2 open · conflicts with
  #106". Each row has its own Merge PR button (existing readiness rules). Closed PRs show
  "closed, not merged" and sit last. A cross-task parent shows "stacked on #84 (axl-1036ef55)",
  linked; a parent shows "stacked under it: #87 (axl-…)".
- **Card:** "PR 3 of 5" (the first PR that is not merged, as text, not a glyph) next to the
  existing stage chip; "stacked on #84" when cross-task.
- **Needs you:** an "Untracked PRs" card (Decision 5). Follows `DESIGN.md`; every state is
  text, both themes.

## Decision 5: open PRs with no task (owner addendum)

Recommended, in order of cost:

1. **Auto-link by short id.** `link_fallback` already links an open PR whose head branch
   (`BranchMatch`) or title (`TitleMatch`) carries an `axl-xxxxxxxx` short id, but only to a
   task with **no** PR. It now **adds** the PR to the task's stack whatever the task holds,
   for branch matches. Title matches still link only a task with no PR (a title mention is a
   reference, not ownership). This catches the stacked PRs agents forget to report.
2. **Untracked PRs list.** Open PRs in a connected repo that match no task are kept in
   `untracked_prs` when they are in trouble: CI failing, conflicting, or carrying review
   findings at or above `review.blocking_severity`. The project page lists them, and a
   "Needs you" card counts them, each with **Create task** (one click: open, unclaimed task
   titled from the PR, PR linked, `linked_by = 'adopted'`) and **Dismiss** (until the head
   moves). No task is created by default.
3. **Opt-in auto-adoption.** Project setting `delivery.adopt_untracked_prs`:
   `off` (default) / `failing` (adopt when in trouble) / `all` (every open PR). Adopted tasks
   are `open` and unclaimed, so new-task wakes and autonomy pickup route them.
   `delivery.adopt_bot_prs` (bool, default false) includes PRs from bot authors (Renovate,
   Dependabot, `*[bot]`).
4. **Budget.** The open-PR list (`GET /pulls?state=open`, one page of 100, ETag) is already
   read for `link_fallback`; untracked PRs reuse it. Their CI read (one request per PR whose
   head moved) and finding read share `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` and run after
   tracked work, so they never starve a task's PRs. Conflict uses the list's `mergeable` word
   only when the single-PR read is cheap (ETag hit); otherwise it waits.

## Guards and races

- `link_pr` for a PR already on another task: `TakenBy`, as today. Branch auto-link never
  moves a PR between tasks.
- `claim_restack` and the auto-complete moves are single guarded statements: two pollers
  (never, single replica) or two cycles produce one wake and one move.
- Retarget reads the child again first and sends the PATCH only if its base is still the
  merged branch; GitHub's 422 (base unchanged / branch gone) is logged and turned into the
  "run this command" note.
- Hooks stay fail-open; nothing here runs in a hook.

## Verified against the code (PR 1)

The plan listed three items as unverified. Answers, read from `origin/main` `bd7c09a7`:

- **Budget and ETags.** The per-cycle cap is `budget::cycle_cap`: a tenth of GitHub's last
  reported remaining budget, never above `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` (default and
  ceiling 100, floor 2; `src/delivery/github/mod.rs`). The PR list the fallback linker reads
  is `GET /pulls?state=all&sort=updated&direction=desc&per_page=50`
  (`poller.rs`, `budget.rs`), **not** `state=open&per_page=100` as written above. It is a
  conditional read: `GithubClient::get` sends `If-None-Match` from the stored ETag and the
  fresh ETag is stored only after the result is applied (`commit_etag`). PR 4 reuses this
  list; an open PR that falls off the 50 most recently updated is not seen until it is
  updated again.
- **Compare.** Exists: `GET /repos/{o}/{r}/compare/{base}...{head}` (`api.rs`), used through
  the `Comparer` trait in `contain.rs` for releases. Force-push detection calls it with
  `{old head}...{new head}`: status `ahead` or `identical` means a fast-forward; `diverged`
  or `behind` means the parent was rewritten. It goes through the same request gate and
  cycle cap.
- **Retarget PATCH.** Not present. The only write today is `GithubClient::merge`
  (`PUT /pulls/{n}/merge`) with the `TokenPurpose::Merge` credential
  (`AXL_GITHUB_MERGE_TOKEN`, or a GitHub App installation token). `GithubClient::retarget`
  (PR 3) is new code on that same credential path: `PATCH /repos/{o}/{r}/pulls/{n}`
  `{"base": ...}`, no token means the "run this command" note.

## Review Focus

- **The `task_prs` rebuild** (SQLite) and its Postgres twin: every column of 0012, 0015 and
  `202611290303` carried; indexes recreated; the backfill of `linked_at`; the CHECK on
  `linked_by` gains `adopted` in both.
- **Every caller of `task_pr` / `task_prs`** (30 references across `src/`, including
  `archive/merge.rs`, `cli/move_cmd.rs`, `stalls.rs`, `ui/needs.rs`, `ui/views.rs`,
  `reservations.rs`, `signals.rs`): each must decide "one PR" or "the stack". A missed caller
  silently follows one PR again.
- **`stack_verdict`**: an unread PR is never clean; a closed PR never blocks; an all-closed
  task never reaches Merged.
- **Wake count** on a force-pushed root of a five-PR stack: exactly one restack wake, zero
  conflict wakes for the four children.
- **Retarget**: only on a write token, only once, only when the base is still the merged
  branch.
- **Budget**: a 5-PR stack plus untracked PRs within `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`.

## Open questions for the owner

1. **Stack on the task vs. subtask per PR.** Recommend the stack (Decision 1).
2. **Auto-adoption default.** Recommend `off`, with the Untracked PRs list and one-click
   Create task. Alternatives: `failing` by default, or `all`.
3. **Bot PRs.** Recommend excluded by default (`adopt_bot_prs = false`), still listed as
   untracked when failing. Alternative: include them, so Renovate failures get an agent.
4. **Title matches.** Recommend they keep linking only tasks with no PR. Alternative: treat
   them like branch matches.
5. **Retarget write.** Recommend on by default (`delivery.retarget_stacked = true`) when a
   write token exists. Alternative: advise only, never write.
6. **Restack wake target.** Recommend the top of the stack's owner. Alternative: the owner of
   each rewritten child.
