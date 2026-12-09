# Auto-merge gated on proven review rounds

Task `axl-bf146c2c` (steps `axl-7d664e95`, `axl-b19d3d41`, `axl-26d5a210`, `axl-78583a12`,
`axl-26ad8752`). Plan revision 2 ("works with any repo's merge settings") approved by the
owner on 2026-12-09, option A (all five steps).

## Problem

The poller already completes a task whose PR is clean (`delivery.auto_complete`), and the
owner can merge from the task page (`delivery.allow_ui_merge`). The merge itself still waits
for a human. The owner wants the poller to merge clean PRs on its own, but only after review
rounds that **can be proven**:

- Today `auto_complete::verdict` counts *any* review on the head by someone other than the
  PR author, and any bot's Codex receipt. Agents push as the owner's GitHub account, so the
  owner's own `COMMENTED` replies prove nothing, and a drive-by account with no access to
  the repository counts as a reviewer.
- `findings::is_codex` is `login.contains("codex")`: any account named `*codex*` counts as
  Codex.
- The GraphQL read fetches no `authorAssociation` or author type for reviews.
- Local reviews leave no trace on GitHub. 41 of the last 60 merged PRs left no review trace.

Every repository configures merging differently: merge commits only, squash only, rebase
only with linear history, merge queues, required approvals, "require branches to be up to
date". Axle must work with all of them and never bypass them.

## What counts as a review round

A **review proof** (`ReviewProof { source, reviewer, head_sha, clean, at }`) is one of:

1. **A PR review** (`APPROVED` or `COMMENTED`) whose commit is the head. `CHANGES_REQUESTED`
   is never a proof (it blocks). `DISMISSED` and `PENDING` are ignored. A review is clean
   when it is `APPROVED` or holds no review comments.
2. **A Codex receipt** in the PR conversation: `Reviewed commit: `<sha>`` or the summary's
   `codex-review-state:v1` with `"status": "completed"` and no findings. Receipts count only
   from a comment whose author GraphQL reports as `Bot` and whose login is exactly Codex's
   (`chatgpt-codex-connector`, with or without `[bot]`).
3. *(step 2)* A check run or commit status from an app on `review.check_apps`.
4. *(steps 3 to 5)* A local receipt from Axle's own reviewer service.

A reviewer **qualifies** only if all of these hold:

- it is a GitHub App (`__typename` `Bot`) or its `authorAssociation` is `OWNER`, `MEMBER` or
  `COLLABORATOR` (write access);
- it is not in the **excluded set**: the PR author, the GitHub users on the PR's last 20
  commits (author and committer), every login in `delivery.agent_identity`, and the merge
  token's user when Axle knows it;
- it is never `github-actions` (a workflow can approve with the repository token);
- it is on `review.reviewers` when that list is not empty.

Logins compare case-insensitively with any `[bot]` suffix removed (GraphQL leaves it out,
REST keeps it).

Today agents push as the owner, so the owner's account is the author and is excluded. Once
agents push as their own GitHub App, the App is excluded instead and the owner's own review
counts as a human review, with no code change.

### Carry-over across a branch update

Updating a branch (a rebase, a merge from the base, or a restack after a squashed parent)
makes a new head, and requiring a fresh review after every update would make auto-merge
useless. A proof on an older head **carries over** to the current head when the PR's own
diff is identical at both. This reuses the patch hash of `review_rounds` (`file_digest`,
`patch_hash`, `ReviewMark::Diff`): the hash of the PR's changed files with hunk headers and
`index` lines left out.

- `ReviewMarks` gains `diff_heads`: every head known to share the stored `diff_hash`. A
  `ReviewMark::Diff` with the same hash adds its head; one with a new hash starts the list
  again. At most 20 heads are kept.
- The patch hash is recorded for a head that holds any qualifying proof (not only Codex's
  rounds), and carried to a new head for any task under `delivery.auto_merge`, claimed or
  delivering.
- A proof on head `H` counts for the current head when both are in `diff_heads` and the
  current head is `diff_head`. If any line of the change differs, the hash differs and the
  proof no longer counts. This behaves the same in merge-commit, squash and rebase repos.

## Policy (project settings)

| Key | Values | Default |
|---|---|---|
| `review.source` | `github`, `local`, `either` | `either` |
| `review.min_rounds` | 1 to 5 distinct qualifying reviewers | 1 |
| `review.reviewers` | logins (at most 32) | empty: any qualifying reviewer |
| `review.github_wait_minutes` | 5 to 1440 | 30 |
| `delivery.agent_identity` | logins (at most 32) | empty |
| `delivery.auto_merge` | `off`, `docs_test_ci`, `small`, `all` | **`off`** |
| `delivery.auto_merge_migrations` | bool | false |
| `delivery.merge_method` | `auto`, `merge`, `squash`, `rebase` | `auto` |
| *(step 2)* `delivery.auto_merge_max_lines` | lines | 200 |
| *(step 2)* `delivery.update_branch` | `off`, `rebase`, `merge`, `auto` | `auto` |
| *(step 2)* `delivery.native_auto_merge` | `off`, `auto` | `auto` |
| *(step 2)* `review.check_apps` | app slugs | empty |

`Kind::Logins` is a new setting kind: a list of GitHub logins, trimmed, lowercased, with a
leading `@` and any `[bot]` suffix removed, deduplicated, at most 32.

The kill switch is `delivery.auto_merge: off` (the default). Step 2 adds a per-PR **Pause
auto-merge** button.

## Adapting to each repo

1. **Ask GitHub instead of copying its rules.** The same GraphQL read now returns the PR's
   `mergeStateStatus` (`CLEAN`, `BLOCKED`, `BEHIND`, `UNSTABLE`, `DIRTY`, `HAS_HOOKS`,
   `DRAFT`, `UNKNOWN`), `reviewDecision`, `baseRefOid`, `isMergeQueueEnabled`, its title,
   changed paths and line counts, and the repository's `mergeCommitAllowed`,
   `squashMergeAllowed`, `rebaseMergeAllowed`, `viewerDefaultMergeMethod` and
   `autoMergeAllowed`. Axle merges only when its own gate **and** GitHub's rules pass. Axle
   never bypasses protection (no admin merge).
2. **Merge method.** The existing picker stays (`MergeMethod::candidates`, retried on
   `MethodNotAllowed`). Under `delivery.merge_method: auto` the repository's default
   (`viewerDefaultMergeMethod`) goes first, then merge commit, squash, rebase among those
   allowed. A fixed method the repository does not allow is a blocker, never a fallback.
3. **Merge queues.** When the base requires a queue, the existing async merge (GitHub picks)
   or `enqueuePullRequest` (GHES) path adds the PR to it. On GitHub Enterprise Server, where
   `isMergeQueueEnabled` may be missing, the gate asks `has_merge_queue` for the base, as the
   UI merge does.
4. **GitHub blocks Axle cannot fix** (`BLOCKED`): required approvals, code owners, required
   checks. Axle does not retry; it shows the reason on the task ("GitHub requires an
   approving review before this PR can merge") and leaves the merge to the owner. `BLOCKED`
   with a merge queue and no review requirement is not a blocker: the queue takes it.
5. **Behind the base** (`BEHIND`). Step 1 reports it as a blocker. Step 2 adds
   `delivery.update_branch` (GitHub's `updatePullRequestBranch`, `REBASE` or `MERGE`; `auto`
   uses rebase when the repository requires linear history or allows only rebase or squash,
   otherwise follows the project's rule), and hands the task back to its owner on a conflict.
6. **Stacks.** A child merges only after its parent PR merged. A parent merged with a merge
   commit leaves the child retargeted; a squashed or rebased parent makes the child restack
   (existing guidance), and the carry-over keeps its reviews.
7. **Native auto-merge** *(step 2)*: when `autoMergeAllowed` and Axle's gate passes, Axle can
   call `enablePullRequestAutoMerge`, and GitHub waits on its own required checks.
8. **Token rights.** If the merge token cannot merge (a push restriction, missing
   `contents:write`), the refusal is recorded once on the head and Axle stops for that head.

## The merge gate

`service::delivery::auto_merge::merge_gate` is pure and returns every `Blocker` that holds:

- `delivery.auto_merge` is `off`, or the PR is outside its class:
  - `docs_test_ci`: the PR title's conventional-commit type is `docs`, `test`, `ci`,
    `style` or `chore(ci|deps|docs|test)`, or every changed path is documentation
    (`docs/`, `*.md`), tests (`tests/`, `test/`, `*_test.*`, `*.test.*`, `*.spec.*`) or CI
    (`.github/`, `.gitlab-ci.yml`, `.circleci/`, `ci/`);
  - `small` *(step 2)*: at most `delivery.auto_merge_max_lines` changed lines. Until step 2
    it is a blocker that says so;
  - `all`: every PR;
- the PR is a draft, closed, or the read is of another head;
- CI is not `passing`;
- fewer than `review.min_rounds` distinct qualifying reviewers (with carry-over);
- an unresolved review thread, or threads not read in full;
- a reviewer's latest decision is `CHANGES_REQUESTED` (anyone, drive-by reviewers
  included), or a review request on the head is unanswered;
- the stack parent has not merged (an earlier open PR of the task, or `stacked_on`);
- the review cap was reached or noted (`review.max_rounds`);
- `migrations/` touched without `delivery.auto_merge_migrations`, or the changed files are
  unknown (more than one read holds);
- the merge method chosen is not allowed by the repository;
- GitHub's `mergeStateStatus` is `BLOCKED` (unless a queue takes it), `DIRTY`, `BEHIND`,
  `UNSTABLE`, `DRAFT` or `UNKNOWN`, each with its own reason.

`decide` wraps the gate: no blockers is `Merge`; the only blocker being too few reviews,
under `review.source: local` (or `either` once `review.github_wait_minutes` passed), is
`WaitForLocal` (acted on in step 4); anything else is `Blocked`.

## Where it runs

In the poller's `verdict` step, after `apply_stack_verdict`: for each task under
`delivery.auto_merge` other than `off`, the gate runs for the **first open PR in the stack**.

- The blockers are stored on the PR row (`task_prs.auto_merge_blockers`, written only when
  they change) and shown on the task page's Delivery panel as "Why this did not
  auto-merge".
- With no blockers, a **guarded claim** (`Store::claim_auto_merge`) sets
  `task_prs.auto_merge_head` to the head only if the PR is open, the head is the stored one
  and no attempt on that head was made. Exactly one attempt per head; a push makes a new
  head and a new attempt.
- The merge goes through `DeliveryService::merge_pr(…, MergeCaller::Auto { receipts })`,
  the refactored `merge_from_ui`. It reads the PR again, merges only with `sha` = the head
  Axle judged (a push in between is refused, 409), uses the same method picker, retry and
  merge-queue path, and the same pending-request bookkeeping. `Auto` skips
  `delivery.allow_ui_merge`.
- It records `auto_merged`, `auto_queued` or `auto_merge_failed` events. The actor is the
  human/system actor with `payload.auto = "merge"`, as every other GitHub-driven move records
  (auto-complete, reopen); a new `Actor` variant would touch every actor column and
  rendering for no gain. The thread note lists the receipts relied on (reviewer, source,
  head).
- A pending async merge from an earlier cycle is checked by the same call without a new
  claim.
- The poller reads the review state of a delivering task's PR for auto-merge once its key
  (head, cursors, CI word, mergeable state) moves, or every `VERDICT_READ_TTL`.

## Local fallback reviewer (steps 3 to 5)

- When no GitHub proof arrives within `review.github_wait_minutes` (under `either`), or at
  once under `local`, Axle queues a leased `review_jobs` row.
- A separate `axl reviewer` service, installed with `axl service install --reviewer`, claims
  it. **The guarded claim refuses any token belonging to the task claimer's agent sessions**,
  so the author never reviews itself.
- It checks out the head cleanly, runs `codex review --base <base_sha>` or Claude, and posts
  a receipt (reviewer, version, host, token, SHAs, findings). Axle stores it (append-only,
  `review_receipts`), posts the `axle/review` commit status, and posts blocking findings as a
  PR review through the existing findings pipeline.
- A local receipt is *attested*, not proven: an enrolled machine could lie. It is bound to its
  token and head and re-checked at merge time. It counts as one reviewer per kind (Codex or
  Claude).

## Build steps (one PR each)

1. **GitHub review sources and the repo-aware gate, auto-merge off by default:** the query
   fields, `review_sources.rs` and carry-over, a stricter `verdict`, the gate and the poller
   hook, the `merge_pr` refactor, the core settings and `Kind::Logins`, the `task_prs`
   columns, and GitHub blockers on the task page. Usable end to end on GitHub reviews.
2. **Branch updates and scopes:** `delivery.update_branch`, native auto-merge, the `small`
   class, check-run sources, the pause button, the receipts list.
3. **`review_jobs` and `review_receipts`** in both backends (RLS, scope triggers, purge
   order, `store_matrix!` tests).
4. **`/v1/review-jobs`**: claim, renew, receipt; enqueueing on `WaitForLocal`; the commit
   status and the findings review.
5. **The `axl reviewer` worker**, the service unit and docs.

## Behaviour changes in step 1

- `delivery.auto_complete` gets stricter: the head counts as reviewed only by a qualifying
  proof. A `COMMENTED` review by an account without write access, by a user named `*codex*`,
  or by an account on the PR's commits no longer completes a task.
- `review.max_rounds` still counts Codex's rounds as before (`codex_rounds`).

## Tests

- Unit tests for `review_sources` and `merge_gate` over each repo shape: merge-only,
  squash-only, rebase-only with linear history, merge queue required, one required approval
  with GitHub `BLOCKED`, `BEHIND`, a stack parent merged by merge commit and by squash, a
  drive-by `NONE` review, a `github-actions[bot]` approval, an author self-review.
- `store_matrix!` tests for the claim and the blockers write.
- The poller end to end against the scripted GitHub stub (`tests/common/github_stub.rs`):
  merge when clean, no second attempt on the same head, blocked by GitHub `BLOCKED`, off by
  default.
