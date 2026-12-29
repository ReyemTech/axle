# Plan: review receipts (`/v1/review-jobs` and the local reviewer)

Design: [`2026-12-29-review-receipts.md`](../specs/2026-12-29-review-receipts.md). Task
`axl-78583a12`. Two PRs: the server half (PR 1, #846) and the worker (PR 2).

## PR 1: server half

1. **Setting.** `review.source` (`github` default, `local`, `either`) in `src/settings.rs`,
   its choice labels in `src/ui/settings.rs`. Under `local` the rule pass runs the
   review-round rule with a zero cap (no GitHub requests).
2. **Queueing.** `src/delivery/engine/local_review.rs`: `due` (pure: when a head is due) and
   `record` (run after `record_review_carry`: read receipts into marks, put the
   `local_review` wait mark, and when live enqueue the job, cancel older heads' jobs, record
   the job id). The store half already exists (`review_jobs`, `review_receipts`).
3. **Gate.** Receipts as `local_review:<kind>` marks; `clean_on` in
   `auto_merge::clean_review` and `auto_complete::unclean`, `answers` in
   `request_answered`. The rule pass adds them for every PR it reads: the decided PR
   (`record`), each stack member (`RulePass::stack`) and each auto-merge candidate
   (`RulePass::candidate`), via `stored_receipt_marks`, only while `review.source` is not
   `github`.
4. **GitHub writes.** `GithubClient::set_commit_status` and `create_review` on a shared
   `post_as` (which `post_comment_as` now uses).
5. **Service and routes.** `src/service/review_jobs.rs` (claim, renew, receipt: lease and
   head checks, server-side `clean`, store, `axle/review` status, findings review) and
   `src/http/review_jobs.rs` (agent tokens only), merged into `/v1`; the engine is nudged
   after a receipt.
6. **Docs.** `docs/http-api.md` (the endpoints), `docs/configuration.md`,
   `docs/delivery.md`, `docs/web-ui.md`.

### Validation

- Unit: `delivery::engine::local_review::tests`, `service::review_jobs::tests`.
- `tests/engine_local_review.rs` (`store_matrix!`, SQLite and Postgres): one job per head,
  shadow queues nothing, `either` waits, older heads cancelled, receipts read back; a
  two-PR task completes only when both PRs have clean receipts; an auto-merge stack whose
  PRs are reviewed only locally clears both.
- `tests/http_review_jobs.rs`: claim, renew, receipt, lease checks, a moved head, 404.
- Settings counts (`every_key_is_classified_for_files`, the UI's section counts).
- Full SQLite suite, `cargo check -p axl --all-targets`, `just lint`, a local Codex review.

## PR 2: the worker (deferred)

1. `axl reviewer` (client half; the thin build must pass): claim a job over `/v1`, check the
   head out cleanly in a scratch worktree, run `AXL_SESSION=off codex review --base
   <base_sha>` or a Claude review, parse findings into `{severity, title, body, path, line}`,
   renew every few minutes while it runs, post the receipt, clean up.
2. `axl service install --reviewer`: a launchd/systemd unit on `src/daemon`.
3. Docs: `docs/cli.md`, and the service in `docs/configuration.md`.
4. Validation: parser unit tests, the worker against a fake server and fake `codex`
   (`tests/common/fake_bin.rs`), unit rendering tests, `cargo check -p axl`.
