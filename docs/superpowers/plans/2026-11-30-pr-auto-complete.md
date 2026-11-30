# Plan: auto-complete a claimed task once its PR is clean

Spec: `docs/superpowers/specs/2026-11-30-pr-auto-complete-design.md`. Task `axl-fb5a9cfe`.

1. **Setting.** `delivery.auto_complete` (bool, default true, per project,
   enforced) in `src/settings.rs`, with `Effective::auto_complete()`. Update the
   key-count assertions (`src/settings.rs`, `tests/ui_settings.rs`, `tests/mcp_tools.rs`).
2. **Event kind.** `TaskEventKind::Reopened` (`reopened`) in `src/domain.rs`.
3. **Store tests.** `tests/store_auto_complete.rs` (`store_matrix!`): the system completion
   (`complete_task`, owner and version guards, note written with it, a second try misses) and
   the reopen (`transition_task` delivering → claimed: owner and stage kept, lease set,
   `reopened` event and note; a stale version misses).
4. **GraphQL.** Response types in `src/delivery/github/api.rs`; `GithubClient::pr_review_state`
   (`POST /graphql`, read token, no redirects, errors in our own words) in `client.rs`.
5. **Verdict.** `src/service/delivery/auto_complete.rs`: the pure verdict (reviewed on head,
   changes requested, unresolved threads, bot receipts) with unit tests, and
   `DeliveryService::apply_pr_verdict` (complete or reopen, note, announce, wake).
6. **Poller.** `WorkKind::Verdict(n)` in `budget.rs`; planned in `review_work` (claimed and
   green, or delivering with moved cursors), run after the cycle's applies in `poller.rs`.
7. **Poller tests** in `tests/github_poller.rs` with the stub: clean completes, stale SHA,
   unresolved thread, blocked, setting off, regress (back to claimed and woken), idempotence.
7b. **Merged PR.** `DeliveryService::complete_on_merge`, called from `apply_pr` after the
   Merged move (and for a task whose Merged stage was recorded earlier): a claimed or blocked
   task completes. Tests in `tests/github_auto_complete.rs` (claimed, last stage, blocked,
   setting off, never reopens).
7c. **Conflict wake.** `WakeTrigger::PrConflict` and `TaskEventKind::PrConflict`;
   `DeliveryService::track_conflict` (`src/service/delivery/conflict.rs`) from `apply_pr`;
   `mergeable` in the GraphQL read; tests in `tests/github_auto_complete.rs` (one wake, no
   second, cleared then again, unknown, new head, never auto-completed). Own commit.
8. **Docs.** `docs/delivery.md` (new section), `docs/web-ui.md` (settings table),
   `docs/configuration.md` if it lists settings.
