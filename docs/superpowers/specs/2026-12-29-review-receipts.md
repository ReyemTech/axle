# Review receipts: `/v1/review-jobs` and the local reviewer

Task `axl-78583a12`, steps 4 and 5 of the auto-merge design `axl-bf146c2c`
(`2026-12-09-auto-merge-proven-reviews-design.md` on the `axl-7d664e95` branch; never merged).
The owner asked on 2026-12-29 for it to be built now. This note maps that design onto
today's code, because the delivery engine (`src/delivery/engine/`) replaced the old
poller that steps 1 and 2 changed.

## What already exists

| Old design | Today |
|---|---|
| Step 1: review proofs, the gate, `review.source`, `review.min_rounds`, `review.github_wait_minutes` | Replaced by the engine's `auto_merge` rule (`decide/auto_merge.rs`). Its review gate is `auto_complete::unclean` (CI, threads, change requests, pending requests, any non-author review on the head) plus `clean_review`: a clean round of the one configured reviewer (`review.reviewer_login`, the `ReviewService` seam) on the head, or carried to it by a rebase. No `review.source`, no `min_rounds`, no `WaitForLocal`. |
| Step 2: update branch, pause, risk scopes | Built in the engine (`auto_restack`, `delivery.auto_merge_paused`, `risk_tiers`). |
| Step 3: `review_jobs`, `review_receipts` | Built and shipped (`202612091559_review_jobs`, `202612231800_review_jobs_effects`): both backends, RLS, triggers, purge order, `store_matrix!` tests in `tests/store_review_jobs.rs`. The store methods (`enqueue_review_job`, `claim_review_job`, `renew_review_job`, `finish_review_job`, `cancel_review_jobs_for_older_heads`, `insert_review_receipt`, `list_review_receipts`) had no callers. |
| Local review before push | `review.local*` and `whoami`'s `review_local`: the authoring agent reviews its own diff before each push. It leaves no trace on GitHub and is the author reviewing itself, so it is not a review proof. |
| "The existing findings pipeline that posts PR reviews" | Does not exist. The engine only reads reviews and threads; Axle posts comments (review requests, cap notes) and thread replies, never a PR review or a commit status. |

So nothing below duplicates engine behaviour: no new tables, and the gate is extended, not
rebuilt.

## Mapping

- **`review.source`** (new, per project): `github` (default, today's behaviour), `local`,
  `either`. Under `local` the review-round rule runs as with
  `review.request_as = none` (no GitHub requests or cap notes): the local reviewer answers. It replaces the old design's `review.source` and `review.github_wait_minutes`;
  `either` reuses `review.first_round_wait` as its wait instead of adding a key.
- **WaitForLocal → `local_review::record`**, run in the rule pass right after
  `record_review_carry` (the same pre-decide hook that already writes marks). An open,
  non-draft PR whose CI is not failing, whose threads are all read and settled, and whose head
  the configured reviewer has not reviewed and no receipt covers, gets a review job:
  at once under `local`; under `either` once `review.first_round_wait` passed since Axle first
  saw the head waiting (a `local_review` mark's `seen_at`) or since the PR became ready,
  whichever is later. Once per head (the mark records the job id); older heads' jobs are
  cancelled. Only when the engine is live; shadow records the wait mark only.
  - Not a new `ActionKind`: queueing a store row is not a forge write, and an action kind
    touches the ledger, shadow comparison and UI labels for no gain.
  - `review.local_reviewer` picks the job's reviewer; `auto` asks for Codex (the server does
    not know which vendor will run the worker).
- **Receipts count in the gate** through marks, not a new context field: the rule pass adds
  each stored receipt as a virtual `local_review:<kind>` mark at its head, for every PR it
  reads: the decided PR, each member of its task's stack and each auto-merge candidate
  (receipts stay the source of truth; nothing is copied). Then:
  - `auto_merge::clean_review` takes a clean local receipt on the head as the clean review;
  - `auto_complete::unclean` takes it as a review on the head;
  - `request_answered` takes any receipt on the head posted at or after a request as its
    answer, so an unanswered `@codex review` does not hold the PR forever under `either`.
  - "One reviewer per kind": the latest receipt of each kind on a head decides that kind.
    The engine has no `min_rounds`, so one clean kind is enough.
  - A receipt does not carry across a rebase: the new head gets its own job.
  - Receipts are read only while `review.source` is not `github`.
- **`/v1/review-jobs`** (agent tokens; `src/http/review_jobs.rs`, `src/service/review_jobs.rs`):
  - `POST /claim` leases the oldest claimable job for 10 minutes. The worker calls without
    a session, so the store's exclusion works on its token: a token any session of the
    task's claimer uses never gets that task's job.
  - `POST /{id}/renew` extends the lease; 409 once it is lost.
  - `POST /{id}/receipt` checks the lease holder (token and lease token) and that Axle's PR row
    still shows the job's head on an open PR (otherwise 409, and the job is cancelled or
    failed), works out `clean` and the worst severity against `review.blocking_severity`
    (the worker's own verdict is not trusted), stores the receipt, ends the job, sets the
    `axle/review` commit status (`success` / `failure`) and posts the blocking findings as
    one `COMMENT` review, inline where a finding names a path and line (all in the body if
    GitHub refuses a line). GitHub posts are best effort and reported in the reply. It then
    nudges the engine to read the repo again.
  - Findings posted inline become review threads, which already block auto-complete and
    auto-merge until resolved.
- **`axl reviewer` worker and its service unit** (step 5): PR 2 (see below; done).

## Size and split

The server half (this PR): the setting, the engine hook and gate changes, the GitHub client's
`set_commit_status` / `create_review`, the service, the routes, tests and docs.

PR 2 (done: `src/cli/reviewer.rs`, `axl service install --reviewer`, docs/cli.md): `axl reviewer` (client half, thin build): claim, a clean checkout of the head in a
scratch worktree, `AXL_SESSION=off codex review --base <base_sha>` or a Claude review, parse
findings into `[{severity, title, body, path, line}]`, renew every few minutes while it runs,
post the receipt; `axl service install --reviewer` on the `src/daemon` launchd/systemd
machinery; `docs/cli.md`. The HTTP contract here is what it codes against.

## Risks

- A local receipt is attested, not proven: an enrolled machine could lie. It is bound to its
  token and head, as the original design accepted.
- With `review.source = local` a clean local receipt alone satisfies auto-merge's review
  gate. That is the point of the setting; it stays `github` by default.
