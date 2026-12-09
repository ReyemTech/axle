# Auto-merge gated on proven review rounds: plan

Spec: `docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md`. Task
`axl-bf146c2c`, one PR per step. Auto-merge stays off by default (`delivery.auto_merge: off`)
until every step has merged, so each PR ships on its own without changing a project that did
not opt in.

## Order and dependencies

| Step | Task | Depends on | Branch base |
|---|---|---|---|
| AM 1/5 sources and gate | `axl-7d664e95` (PR #254) | none | `main` |
| AM 2/5 branch updates and scopes | `axl-b19d3d41` | AM 1/5 (gate, `merge_pr`, settings) | stacked on AM 1/5 |
| AM 3/5 review jobs store | `axl-26d5a210` (PR #253) | none (store only) | `main` |
| AM 4/5 `/v1/review-jobs` | `axl-78583a12` | AM 1/5 (`WaitForLocal`), AM 3/5 (store) | `main` after both merge |
| AM 5/5 `axl reviewer` worker | `axl-26ad8752` | AM 4/5 (endpoints) | `main` after AM 4/5 |

AM 1/5, AM 2/5 and AM 3/5 touch different files and run in parallel; AM 2/5 restacks onto
`main` once AM 1/5 merges. Migrations use `YYYYMMDDHHMM_` names and depend on no pending
migration of another branch (AM 1/5: `202612091605_auto_merge.sql`; AM 3/5:
`202612091559_review_jobs.sql`).

## AM 1/5: GitHub review sources and the repo-aware gate (this PR)

- **Files.** `src/delivery/github/api.rs` and `client.rs` (GraphQL fields: `authorAssociation`,
  author `__typename`, `mergeStateStatus`, `reviewDecision`, `baseRefOid`,
  `isMergeQueueEnabled`, title, files, line counts, commit users, the repository's merge
  settings); `src/delivery/github/review_sources.rs` (new: `ReviewProof`, who qualifies, the
  excluded set, Codex by exact login and `Bot` type); `src/service/delivery/auto_complete.rs`
  (stricter `verdict`, `head_proofs`); `src/service/delivery/review_rounds.rs` (`diff_heads`
  carry-over); `src/service/delivery/auto_merge.rs` (new: `merge_gate`, `decide`, `methods`);
  `src/service/delivery/merge.rs` (`merge_pr` with `MergeCaller::Auto`, bound to the gated PR
  and head); `src/delivery/github/poller.rs` (the gate after `apply_stack_verdict`, on
  reads of this cycle only); `src/settings.rs` and `src/ui/settings.rs` (`Kind::Logins`,
  `review.source`, `review.min_rounds`, `review.reviewers`, `review.github_wait_minutes`,
  `delivery.agent_identity`, `delivery.auto_merge`, `delivery.auto_merge_migrations`,
  `delivery.merge_method`); `task_prs.auto_merge_head` and `auto_merge_blockers`
  (migration, `src/store/github.rs`, both backends, `metered.rs`, `pausing_store.rs`);
  `src/ui/task_page.rs`, `templates/task.html`, `static/app.css` ("Why this did not
  auto-merge"); docs `delivery.md`, `configuration.md`, `web-ui.md`, `security.md`.
- **Validation.** Unit tests in `review_sources.rs` and `auto_merge.rs` over the repo-shape
  matrix below. `store_matrix!` tests in `tests/store_delivery_github.rs` for
  `claim_auto_merge` (one attempt per head) and the blockers write. Poller end to end against
  `tests/common/github_stub.rs` in `tests/github_auto_complete.rs`: off by default, merge
  once per head, GitHub `BLOCKED` shown and never merged, the author's own review never
  counts. `tests/delivery_merge.rs`: an auto-merge whose PR or head changed under the merge
  lock merges nothing. `tests/github_pr_stack_follow.rs`: a cached verdict never auto-merges.
  `tests/ui/github_source.rs` and `tests/ui_settings.rs` for the task page and settings.

## AM 2/5: branch updates and scopes

- **Files.** `src/settings.rs` and `src/ui/settings.rs` (`delivery.update_branch`,
  `delivery.native_auto_merge`, `delivery.auto_merge_max_lines`, `review.check_apps`);
  `src/delivery/github/client.rs` (`updatePullRequestBranch`, `enablePullRequestAutoMerge`,
  check runs and commit statuses as proofs); `src/delivery/github/review_sources.rs` (check-run
  sources on `review.check_apps`); `src/service/delivery/auto_merge.rs` (the `small` class,
  `BEHIND` acted on instead of reported, the token-rights blocker recorded once per head);
  `src/delivery/github/poller.rs` (branch update, then native auto-merge or `merge_pr`;
  a conflict hands the task back to its owner); a migration for the per-PR pause and the
  token-rights refusal; `src/ui/task_page.rs`, `templates/task.html`, `src/ui/actions.rs`
  (**Pause auto-merge** button with CSRF, the receipts list); docs `delivery.md`,
  `configuration.md`, `web-ui.md`.
- **Validation.** Unit tests for the `small` class, the update method per repo shape and the
  token-rights blocker. Poller end to end against the stub: `BEHIND` updated by rebase in a
  linear-history repo and by merge otherwise, a conflict hands the task back, native
  auto-merge enabled once, paused PRs never merge, a check-run proof from an app on
  `review.check_apps` counts and one from any other app does not. UI tests for the pause
  button and the receipts list.

## AM 3/5: `review_jobs` and `review_receipts` store (PR #253)

- **Files.** `migrations/{sqlite,postgres}/202612091559_review_jobs.sql`;
  `src/store/review_jobs.rs` (request and outcome types); `src/store/{sqlite,postgres}/
  review_jobs.rs`; delegates in both backends' `mod.rs`, `src/store/mod.rs`,
  `src/store/metered.rs`, `tests/common/pausing_store.rs`; RLS and scope triggers
  (`src/store/scopes.rs`); purge order (`src/store/archive.rs`); `docs/architecture.md`.
- **Validation.** `tests/store_review_jobs.rs` (`store_matrix!`: enqueue once per head, leased
  claim, renew, expiry, the claim refusing the task claimer's own tokens, receipts
  append-only), `tests/store_isolation/review_jobs.rs`, `tests/pg_rls.rs`,
  `tests/store_scope.rs`, `tests/store_archive.rs`, `cargo test --test migrations`.

## AM 4/5: `/v1/review-jobs` and receipts

- **Files.** `src/http/v1.rs` (claim, renew, receipt endpoints, bearer auth, rate limits);
  `src/service/delivery/` (enqueue on `AutoMergeDecision::WaitForLocal` under
  `review.source: local`, or `either` once `review.github_wait_minutes` passed; a stored
  receipt as a `ReviewProof` bound to its token and head, re-checked at merge time);
  `src/delivery/github/client.rs` (the `axle/review` commit status); the findings pipeline
  (blocking findings posted as a PR review); `src/delivery/github/poller.rs` (acting on
  `WaitForLocal`); docs `http-api.md`, `delivery.md`, `configuration.md`.
- **Validation.** `tests/http_v1.rs` (claim, renew, receipt; a token of the task claimer's
  sessions is refused; a receipt for another head is refused). Poller end to end: enqueue on
  wait and on `local`, a clean local receipt merges, a receipt with blocking findings posts a
  review and does not merge, the commit status is posted once per head.

## AM 5/5: the `axl reviewer` worker

- **Files.** `src/cli/` (new `reviewer` subcommand: claim, clean checkout of the head,
  `codex review --base <base_sha>` or Claude, receipt post, lease renewals); `src/cli/service.rs`
  and `src/daemon/{launchd,systemd}.rs` (`axl service install --reviewer` unit);
  `src/install/` manifest entries; docs `cli.md`, `delivery.md`, `configuration.md`.
- **Validation.** Tests with fake `codex` and `git` through `tests/common/fake_bin.rs`: a
  clean review posts a clean receipt, findings are carried, a lease lost mid-review posts
  nothing, the checkout is of the claimed head only. `tests/daemon.rs` for the unit files.

## Repo-shape matrix

The gate's unit tests (AM 1/5) and the update and native auto-merge tests (AM 2/5) run over
the same shapes: merge commits only; squash only; rebase only with linear history; merge queue
required (github.com and GHES, where `has_merge_queue` answers); one required approval with
GitHub `BLOCKED`; `BEHIND`; a stack parent merged by merge commit and by squash (carry-over
keeps the reviews when the PR's own patch hash is unchanged). Each reviewer case runs on them:
a drive-by `NONE` review, a `github-actions[bot]` approval, an author self-review, a
`*codex*` user that is not Codex's app.

## Checks for every step

`cargo fmt --check`, `cargo clippy --all-targets --features pg-tests -- -D warnings`, the
step's test binaries on SQLite and with `--features pg-tests` on Postgres, and a local review
round before each push.
