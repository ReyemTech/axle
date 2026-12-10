# Delivery engine 8/8: remove the old GitHub poller — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The delivery engine owns every delivery duty the old poller had, the old poller's
code is deleted, and the engine runs whenever a GitHub credential is configured.

**Architecture:** Every duty is first given an engine owner: the nine rules stay as they are;
everything the poller did that was *not* a rule (writing Axle's PR rows, CI and review state,
findings, file reservations, fallback links, stack parents, the restack and "GitHub
retargeted it" notes, health, token expiry, nudges) moves into a new engine service, the
**projector** (`delivery::engine::project`), which the observer calls right after it stores
a snapshot, and into a small **engine handle** that replaces `PollerHandle`. Then
`delivery.engine_rules` stops naming the poller, `AXL_ENGINE_SHADOW` and
`AXL_ENGINE_RULES_FORCE_POLLER` go, and `src/delivery/github/poller*` is deleted with the
service code only it called.

**Tech Stack:** Rust, axum/askama, sqlx (SQLite + Postgres), GitHub GraphQL + REST.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md` (§8 "Done when every
rule runs on the engine … Then the old poller's code is removed"; delivery plan step 8).

## Global Constraints

- **Merge only after shadow evidence.** The PR body says: merge only after the Shadow tab of
  the deployed DE 7/8 build shows no unexplained differences for every rule (spec §8).
- No migration renames or drops anything. Tables only the poller wrote stay (see "Left in
  place"); a new migration may only add. This plan adds none.
- Every behaviour the old poller had keeps a test (the test map below); no test is deleted
  without its behaviour being pinned by an engine test or named as poller-internal mechanics
  the engine does differently (ETags, per-cycle request caps).
- No token text in any log, row or error (credential labels only).
- Docs change in the same commits (`delivery.md`, `configuration.md`, `architecture.md`,
  `web-ui.md`, `cli.md`, `metrics.md` where they name poller settings); Helm values if they
  name them.

## Inventory: every duty of the old poller, and its engine owner

| # | Old poller duty | Where it lived | Engine owner after this plan |
|---|---|---|---|
| 1 | PR state into `task_prs` (state, head, base, title, mergeable, merge sha/time, default branch) | `run_cycle` Pull/PullList → `DeliveryService::apply_pr` | **missing → projector** `apply_change` from the neutral snapshot (`observed_pr`) |
| 2 | Merge → Merged stage, merge completion, stack followers (`settle_merge`, `settle_followers`) | `apply_pr` | rules `stage_merged`, `auto_complete` (exist; followers via `SETTLED_FOLLOW` and stack context) |
| 3 | Conflict episodes (`pr_conflict` events) and the conflict note | `apply_pr` → `track_conflict` | episode event: **missing → projector** (via `apply_change`); note: rule `conflict_note` |
| 4 | Changed-row board refresh (`CiChanged` notify) | `apply_pr` | **missing → projector** (`apply_change`) |
| 5 | End file reservations of a merged/closed PR | `apply_pr` → `clear_pr_files` | **missing → projector** (`apply_change`) |
| 6 | CI word, failing names, `ci_failing_since` into `task_prs` | `checks_and_reviews` → `apply_ci` | **missing → projector** `record_ci` from `Checks`; note: rule `ci_note` |
| 7 | Changed files → `pr` reservations and `pr_overlap` events | Files work → `apply_pr_files` | **missing → projector**, applied once per new head from the adapter's full REST file list (renames keep the old path) |
| 8 | Review state, review rounds, Codex-reviewed commits | `apply_reviews` → `record_review` | **missing → projector** `record_reviews` (`ReviewService::rounds`) |
| 9 | Findings (P-badge review comments), answered/outdated, deleted | `apply_reviews`, `apply_finding_reads` | **missing → projector** from review threads (GraphQL now reads each thread's first comment `databaseId` and the other commenters) |
| 10 | Review-feedback note and wake; owner's own replies do not wake | `apply_reviews` | rule `findings_note` (exists; an owner's reply leaves the open set unchanged, so no new note — the poller's "skipped wake" audit row is not written, see Calls 7) |
| 11 | Review rounds: request, "round wanted" note, cap comment, carry-forward, cap mark | `verdict` → `review_round` | rule `review_round` (exists); the cap mark `cap_reached` on `task_prs`: **missing → perform** (`engine_review_cap` also calls `reach_review_cap`) |
| 12 | Auto-complete clean stack, reopen on new findings | `verdict` → `apply_stack_verdict` | rule `auto_complete` (exists) |
| 13 | Fallback link by short id (branch/title), several-match candidates on the task page | PullList → `link_fallback`, `PollerHandle::candidates` | **missing → projector** `link_recent` over a new `Forge::recent_changes` read (open, closed and merged PRs, newest updated first, 50), candidates on the engine handle |
| 14 | Cross-task stack parents (`set/clear_pr_stack_parent`) | `sync_stack_parents` | **missing → projector** `sync_stack_parents` (repo pass) |
| 15 | Restack note after a parent force-push (markers, note, wake, `restack_sha` claim) | `notify_rewritten_stacks` | **missing → projector** `restack` (parent head moved with open children and the old head is not in the new head: `Forge::contains`) |
| 16 | Stacked retarget after a parent merges (PATCH or command note) | `retarget_merged_children` | rule `stack_retarget` (exists) |
| 17 | "Parent merged; PR #N now targets X" when GitHub retargeted the child itself | `retarget_merged_children` | **missing → projector** `noticed_retarget` (the stored base was a merged parent's branch, the new base is where it merged) |
| 18 | Restack guidance from the merge method of the merged chain | `merge_restack_guidance` | **missing → rule** `stack_retarget` carries `guidance` from its parents' `merge_method` |
| 19 | `delivery.retarget_stacked` | `retarget_merged_children` | rule `stack_retarget` (exists) |
| 20 | Releases/tags → Released, version records, delivery ids | `poller/releases.rs` → `apply_release` | rule `release_stage` (exists); **missing → perform** through `apply_release` (version record and signal log, per-task delivery id) |
| 21 | Tasks already Released recorded in later versions that contain them | `releases.rs` `released`/`note_released` | **missing → rule** `release_stage` emits `AdvanceReleased` for the newest contained release once a task is at Released and waits for Deployed |
| 22 | Deployments → Deployed | `poller/deploys.rs` → `apply_deploy` | rule `deploy_stage` (exists); **missing → perform** through `apply_deploy` |
| 23 | Repair delivering tasks parked at their final stage, once per process | `run_cycle` → `reconcile_final_stages` | **missing → engine start** (`ShadowEngine::run`, renamed `Engine`) |
| 24 | Source health per token and per project repo (banner, Projects page) | `on_error`, `health` | **missing → observer** `report_health` from `ObserveError` classes |
| 25 | Backoff after rate limits and failures | `Backoff`, `repo_skip` | engine queue `retry_at` and transport lanes (exist) |
| 26 | Token expiry on the admin page | `PollerHandle::token_expires` | **missing → engine handle**, read from the transport's `github-authentication-token-expiration` |
| 27 | **Recheck now** and UI-merge nudges | `PollerHandle::nudge` | **engine handle** `nudge` (the engine already drained nudges) |
| 28 | Webhook wake | `PollerHandle::wake_engine` | engine handle |
| 29 | `/v1` and UI readers of poller-written columns (`ci_state`, `review_rounds`, `mergeable`, findings, reservations) | many | unchanged readers; the projector writes the same columns |
| 30 | Metrics `axl_github_cycle_*`, tick loop `github_poller` | `cycle_once` | removed; the engine's `axl_engine_*` metrics stay (docs say so) |
| 31 | Settings: `AXL_GITHUB_POLL_SECS`, `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` | config | `AXL_GITHUB_POLL_SECS` stays (reconcile interval without healthy webhooks); `…MAX_REQUESTS_PER_CYCLE` removed (the engine's budget is `SHADOW_BUDGET_PERCENT`, now `ENGINE_BUDGET_PERCENT`) |
| 32 | Embedder `Poller::cycle_once(cap)` | public API | `Engine::tick_once` (documented in `delivery.md`) |
| 33 | Shadow comparator (old side) | `compare::old_side` | built-in rules are live: no shadow diff is written for them; custom rules in `shadow` still record (`NO_LEGACY`) |

## Calls (mine, for the owner to check)

1. **`delivery.engine_rules` stays, for embedder rules only.** Built-in rules are always
   `engine`; a stored entry for a built-in rule is accepted and shown as ignored on the
   Engine page. `poller` is still accepted as a word (so existing settings keep loading) and
   reads as `shadow`.
2. **`AXL_ENGINE_RULES_FORCE_POLLER` is removed.** There is nothing to fall back to; a pause
   switch would leave tasks unowned and is not asked for. Set, it is ignored with a startup
   warning (as is `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`). `Cutover` is gone:
   `owners::owner(settings, rule)` is a pure function.
3. **`AXL_ENGINE_SHADOW` is removed**: the engine runs whenever a GitHub credential exists.
   Set, it is ignored with a startup warning.
4. **No switch grace.** It covered a poller cycle mid-flight; there is none. Backfill still
   runs at start for every in-flight PR, so an upgrade from a poller-era database does not
   repeat a note or review request.
5. **The projector is an engine service, not a rule.** It writes Axle's own records of what
   the forge says (G1: state, not decisions) and needs the row's previous state (old head,
   old base), which the rule pass no longer sees once it is written.
6. **Review cursors are frozen.** `task_prs.review_cursor` / `review_comment_cursor` fed only
   the poller's note; the engine decides notes from the snapshot. The columns stay.
7. **The "skipped wake" audit row for an owner's own review replies is not written.** The
   behaviour it recorded (no note, no wake) is kept; the row needed per-reply ids the
   GraphQL read does not carry. This is the one audit detail dropped; `docs/delivery.md` says so.
8. **Releases go through `apply_release` / `apply_deploy`** with delivery id
   `github:release:<id>:<task short id>` (one per task, so two tasks in one release are both
   applied), so versions, the signal log and deploy-by-version keep working.
9. **UI merges record the PR row at once** (`apply_change`); the Merged stage and the merge
   completion follow on the engine's next pass (the merge nudges it), since `stage_merged`
   and `auto_complete` are engine rules now.
10. **Order of a drain:** merged and closed snapshots are projected before open ones, so a
   stacked child read in the same pass sees its parent's merge.
11. **Left in place for a future cleanup:** `github_etags` (poller ETag cache), the
   `review_cursor`/`review_comment_cursor` columns, `engine_shadow_diffs` rows of built-in
   rules (pruned by retention).

## Review Focus

1. A PR linked by the fallback match is observed and projected on the next drain, not lost
   (Task 3 test `fallback_link_then_projects`).
2. A projector failure for one PR (store error) does not stop the other PRs of the item
   (Task 2 test `one_pr_failing_does_not_stop_the_others`).
3. Upgrade from a poller-era database: backfill at start prevents a second review request and
   second CI note (existing `engine_backfill` tests, kept).
4. Two tasks in one GitHub release both move to Released (Task 5 test).
5. A repo the credential cannot read marks that project `no_access` and leaves the token
   healthy (Task 4 test).

---

Built in this order: Tasks 2–5 first (the engine took on each duty while the poller still
existed), then Task 1 with Task 6 (the handle replaced `PollerHandle` when the poller went).

### Task 1: The engine handle

**Files:** create `src/delivery/engine/handle.rs`; modify `src/http/mod.rs` (`AppState::engine`
replaces `poller`), `src/ui/actions.rs`, `src/ui/task_page.rs`, `src/ui/admin.rs`,
`src/http/forge.rs`, `src/delivery/engine/shadow.rs`. Test: unit tests in `handle.rs`.

**Produces:** `EngineHandle` (Clone): `nudge(RepoRef)`, `wake()`, `take_nudges() -> Vec<RepoRef>`,
`async nudged()`, `set_running(bool)`, `running() -> bool`, `set_candidates(&RepoRef, Vec<(TaskId, Vec<CandidatePr>)>)`,
`candidates(TaskId) -> Vec<CandidatePr>`, `set_token_expires(Option<OffsetDateTime>)`, `token_expires()`.
`LogSink`/`stderr_log` move to `delivery::engine::log`.

- [ ] Tests `nudges_are_taken_once`, `candidates_by_task`; implement; commit `refactor: an engine handle for nudges, candidates and token expiry`.

### Task 2: The projector (rows from snapshots)

**Files:** create `src/delivery/engine/project.rs`; modify `src/delivery/engine/model.rs`
(`Comment.number: Option<i64>`, `Thread.repliers: Vec<String>`, `ChangedFile.previous_path`),
`src/delivery/engine/github/{query,map,mod}.rs` (thread `databaseId` and repliers; REST file
names kept), `src/delivery/engine/observe.rs` (call the projector after each upsert),
`src/service/delivery/github.rs` (`apply_change(&store::PrSnapshot)`, `record_ci`,
`record_reviews(ReviewFacts)` replace the REST-typed entry points). Test: `tests/engine_project.rs`.

**Produces:** `Projector::new(store, clock, delivery, reviewer, log)`;
`async project(&self, snap: &PrSnapshot, previous: Option<&PrSnapshot>) -> Result<(), DeliveryError>`.

- [ ] Tests: `projects_state_head_and_mergeable`, `merge_ends_reservations`,
  `conflict_episode_once_per_head`, `ci_word_and_failing_since`, `files_once_per_head_with_renames`,
  `review_state_rounds_and_codex_commits`, `findings_recorded_answered_outdated_and_gone`,
  `one_pr_failing_does_not_stop_the_others`; implement; commit `feat: project engine snapshots into Axle's PR rows`.

### Task 3: Fallback links, candidates, stack parents

**Files:** `forge.rs` (`recent_changes(repo) -> Option<Vec<RecentChange>>`), GitHub adapter
(REST `/pulls?state=all&sort=updated&direction=desc&per_page=50`), `project.rs`
(`link_recent`, `sync_stack_parents`), `service/delivery/github.rs` (`link_fallback` over
`RecentChange`). Test: `tests/engine_project.rs`.

- [ ] Tests: `branch_match_links`, `title_match_links_only_a_task_without_pr`,
  `two_matches_become_candidates`, `fallback_never_replaces_a_link`,
  `fallback_link_then_projects`, `cross_task_stack_parent_set_and_cleared`; commit `feat: fallback links and stack parents from the engine`.

### Task 4: Restack, noticed retargets, guidance, health, token expiry, final-stage repair

**Files:** `project.rs` (`restack`, `noticed_retarget`), `decide/stack_retarget.rs`
(`guidance(parents)`), `ActionKind::{RetargetPr, NoteRetargetCommand}` gain `guidance`,
`observe.rs` (`report_health`), `github/transport.rs` (token expiry), `shadow.rs`
(`reconcile_final_stages` at start). Test: `tests/engine_project.rs`, `tests/engine_observe.rs`.

- [ ] Tests: `force_pushed_parent_notes_the_leaf_once`, `fast_forward_parent_is_quiet`,
  `github_retargeted_child_is_told_once`, `guidance_names_merge_commits_or_squash`,
  `health_token_and_project_scopes`, `token_expiry_reaches_the_handle`,
  `start_repairs_final_stage_tasks`; commit `feat: restack notes, retarget notices, health and token expiry from the engine`.

### Task 5: Releases and deployments through the signal service

**Files:** `perform.rs`, `engine_effects.rs` (`engine_release`, `engine_deploy`),
`decide/release_stage.rs` (carry a Released task into the newest containing release).

- [ ] Tests: `two_tasks_in_one_release_both_move`, `release_records_the_version`,
  `released_task_carried_into_a_later_version`, `deploy_moves_by_version`; commit `feat: engine releases and deployments through the signal service`.

### Task 6: The engine owns everything; delete the old poller

**Files:** delete `src/delivery/github/poller.rs`, `poller/`, `budget.rs` (if unused); trim
`service/delivery/{github,auto_complete,review_rounds,conflict}.rs` and `client.rs` of code
only the poller called; `owners.rs` (no `Poller`), `settings.rs`, `config.rs`
(`engine_shadow`, `engine_rules_force_poller`, `max_requests` gone), `rules.rs`/`execute.rs`
(no grace, no comparator for built-ins), `shadow.rs` → engine runs whenever GitHub is
configured, `main.rs`, `metrics.rs`, UI (Engine page owners, Projects health text),
docs, Helm. Tests: delete the old poller test files only with the map below satisfied.

- [ ] Engine-ownership end-to-end tests (`tests/engine_ownership.rs`):
  `stack_retarget_is_sent_once_by_the_engine`, `release_stage_moves_by_the_engine`,
  `deploy_stage_moves_by_the_engine`, `codex_review_comment_is_posted_to_github` (stub
  GitHub, the real `ServicePerformer` and `GithubClient`).
- [ ] Commit `feat!: the delivery engine owns every delivery rule; remove the old GitHub poller`.

## Test map (old poller test → engine test)

| Old test (file) | Behaviour | Engine test |
|---|---|---|
| `github_poller`: `pr_state_and_ci_read…`, `merge_into_default_moves_to_merged`, `merge_completes_at_last_stage`, `merge_during_review_recorded` | state, CI, Merged | `engine_project::projects_state_head_and_mergeable`, `ci_word_and_failing_since`; `engine_decide` stage_merged tests; `engine_ownership::release_stage_moves_by_the_engine` (Merged then Released) |
| `merge_into_other_branch_stalls`, `closed_unmerged_stalls` | stall shown | `engine_project::projects_state_head_and_mergeable` (state rows feed `stack_stall`, unit-tested in `service::delivery::github`) |
| `ci_failing_note_once_per_sha`, `ci_failing_wakes_*`, `passing_ci_does_not_wake` | CI note | `engine_effects::engine_effect_ci_note_once`, `engine_decide` ci_note |
| `review_comments_posted_once`, `review_activity_wakes_the_owner`, `own_review_replies_do_not_wake_the_owner` | findings note | `engine_effects::engine_effect_findings_note`, `engine_decide` findings_note (author-opened threads excluded) |
| `branch_match_links`, `title_match_links`, `two_matches_link_nothing`, `fallback_never_replaces_reported_link`, `candidates_come_back_after_a_restart` | fallback | Task 3 tests |
| `rate_limit_pauses_until_reset`, `unauthorized_stops_and_retries`, `not_found_marks_no_access`, `token_never_logged` | health, backoff, secrets | `engine_project::health_token_and_project_scopes`, `engine_github` transport limit tests, `engine_observe` error-class tests |
| `nudge_puts_the_repo_first` | Recheck now | `engine_runner::nudge_enqueues_without_reconcile`; `handle::nudges_are_taken_once` |
| `review_rounds_and_findings_are_counted…`, `older_findings_settle…`, `open_findings_are_refreshed…` | rounds, findings | `engine_project::review_state_rounds_and_codex_commits`, `findings_recorded_answered_outdated_and_gone` |
| `pr_files_become_reservations…`, `a_merged_pr_ends_its_reservations`, `pr_files_follow_pages…`, `overlapping_open_prs…`, `pr_files_longer_than_one_cycle…` | reservations | `engine_project::files_once_per_head_with_renames`, `merge_ends_reservations`; `store_pr_reservations` (store, unchanged) |
| ETag/cap/pagination mechanics (`cycle_respects_cap…`, `cap_follows_remaining_budget`, `not_modified_changes_nothing`, `deferred_work_advances…`, `*_pagination*`, `ci_refetch…`, `*_etags`, `review_pages_never_push…`, `cycle_once_*`) | poller internals | superseded: engine transport budget and GraphQL paging (`engine_github`, `engine_observe`) |
| `github_auto_complete` (clean/receipt/head/threads/blocked/setting/reopen/merge completion/races) | auto-complete | `engine_decide` auto_complete tests, `engine_effects::engine_effect_completes_and_reopens` |
| `github_auto_complete` conflict tests | conflict episodes and note | `engine_project::conflict_episode_once_per_head`, `engine_effects::engine_effect_conflict_note` |
| `github_auto_complete` review-round tests | rounds | `engine_decide` review_round tests, `engine_effects::engine_effect_review_request_uses_the_review_mark`, `engine_ownership::codex_review_comment_is_posted_to_github` |
| `github_releases` | releases, tags, deployments, versions | `release_stage` unit tests (incl. carry and other-environment note), `engine_release_effects::{two_tasks_in_one_release_both_move, released_task_carried_into_a_later_version, deploy_moves_and_another_environment_is_noted}`, `engine_ownership::{release_stage_moves_by_the_engine, deploy_stage_moves_by_the_engine}`, `engine_observe` release-read tests; `release_follows_the_merge_into_the_default_branch` → the observer compares the task's recorded Merged commit (`InFlight::merged_sha`) |
| `github_stacked_merges` | followers, stalls | `engine_decide` stage_merged/auto_complete landing tests |
| `github_pr_stack_follow` | stacks, retarget, fallback child | `engine_decide` stack tests, `engine_project::{fallback_link_then_projects, cross_task_stack_parent_set_and_cleared, force_pushed_parent_notes_the_leaf_once, fast_forward_parent_is_quiet, github_retargeted_child_is_told_once}`, `restack::guidance_names_merge_commits_or_squash`, `engine_ownership::stack_retarget_is_sent_once_by_the_engine` |
| `engine_cutover` (DE 7/8: `poller_skips_*`) | the poller skipping engine-owned rules | removed with the poller; ownership is `engine_live::executor_per_rule_owners` |
| `github_contain` | the poller's release containment planner | removed with the poller; containment is `Forge::contains` (`engine_github`, `engine_observe`) |
| `metrics::a_poller_cycle_counts_requests_and_304s` | request metrics, tick timing | `metrics::github_reads_count_requests_and_304s_and_the_engine_tick_is_timed` |
