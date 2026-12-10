# Delivery engine DE 3/8: decide and act (shadow). Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The shadow engine decides, for every in-flight PR it has a snapshot of, what each of
its first three rules (CI notes, findings notes, review rounds) would do, records every
decision with its reason in `engine_actions`, compares them with what the old poller did in
`engine_shadow_diffs`, and shows both on a new Engine page and on the task page. It sends
nothing.

**Architecture:** A pure `decide(snapshot, marks, ctx, now) -> Vec<Decision>` (one decision per
rule per run, `Act` or `Skip { rule, reason }`) runs inside a `RulePass` after each shadow
tick's drain. A per-repo `Executor` in record-only mode turns decisions into `engine_actions`
rows (one row per PR, head, rule and decision; a repeat only bumps `last_seen_at` and
`seen_count`). A pure comparator reads what the old poller did (task notes and `task_prs`
review marks) and writes one `engine_shadow_diffs` row per PR, head and rule. Review-service
specifics (Codex's trigger, receipts, badges, bot identity) sit behind a `ReviewService` trait
with a Codex adapter.

**Tech Stack:** Rust 2024, axum, askama, htmx (vendored), sqlx 0.9 (SQLite and Postgres),
`time`.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md` (§3 marks, §4 Decider,
§5 Executor, §8 Shadow, §9 Observability, calls 4, 6, 7, 10). Conventions from the DE 1/8 and
DE 2/8 plans. The Engine page shell matches the DE 1b plan
(`feat/axl-34a9697e-engine-page`, `docs/superpowers/plans/2026-12-09-delivery-engine-1b-engine-page.md`),
which is built on top of this branch and adds the Health tab.

**Branch:** `feat/axl-8b88265d-decide-act`, stacked on `feat/axl-e7219cdc-credentials` (PR #262).

## Global Constraints

- Store recipe (AGENTS.md): trait method in `src/store/mod.rs`; shared types in
  `src/store/engine.rs`; bodies in `src/store/{sqlite,postgres}/engine.rs`; one-line delegates
  in both backends' `mod.rs`, a timed delegate in `src/store/metered.rs`, a delegate in
  `tests/common/pausing_store.rs`. Each new behaviour gets a `store_matrix!` test; each new
  read a `pg_scope_matrix!` isolation test in `tests/store_isolation/engine.rs`.
- Migration `202612100100_engine_decisions.sql` in both `migrations/sqlite/` and
  `migrations/postgres/`. No foreign keys. New scoped table: `scope_id NOT NULL`, SQLite
  triggers `<t>_scope_required`/`<t>_scope_fixed`, Postgres `DEFAULT axl_current_scope()`,
  `ENABLE` + `FORCE ROW LEVEL SECURITY`, policy `axl_scope`, an index led by `scope_id`.
  Scoped tables go from **53 to 54** (`PURGE_ORDER`, `tests/pg_rls.rs`,
  `tests/store_scope.rs`, the archive `TableSpec` list, `tests/store_archive.rs` `LATER`,
  `tests/common/archive_seed.rs`).
- Time comes from `Clock` in Rust; SQL never calls `now()`.
- The shadow engine sends no forge write and writes no task, message, note or mark. It writes
  `engine_work`, `pr_snapshots`, `engine_actions` and `engine_shadow_diffs` only.
- `AXL_ENGINE_LOG_RETENTION_DAYS` (default 30, `0` keeps forever) prunes `engine_actions`
  and `engine_shadow_diffs` by `last_seen_at`, in `ENGINE_PRUNE_BATCH` batches.
- UI: DESIGN.md and PRODUCT.md. Every chip is a word; no meaning by colour or glyph alone;
  light and dark through existing tokens; tables reuse `.usage-scroll` + `.usage-table`;
  filters reuse `.usage-filters`; the tab strip is `<nav class="segmented" aria-label="Engine views">`;
  read-only pages (GET only, no new POST); peer text escaped by askama.
- Rule names (stored words): `ci_note`, `findings_note`, `review_round`. Action kinds:
  `note_ci_failing`, `note_findings`, `request_review`, `note_review_wanted`,
  `note_review_cap`. Verdicts: `match`, `mismatch`, `engine_only`, `old_only`.

## Review Focus

1. **A rule that silently returns nothing.** `decide` must return exactly one decision per
   rule in `RULES` for any snapshot, including a merged PR, a draft, an unlinked PR and empty
   lists. Test: `decide_returns_one_decision_per_rule` over a table of snapshots.
2. **The same decision recorded twice as two rows** (log growth, call 7). Test:
   `record_engine_action_repeats_bump_count` and the executor test with three runs.
3. **A comparison that hides a difference** (anti-goal, call 4): the old poller requested a
   round, the engine's later snapshot sees the request pending and skips. Comparing the
   latest engine row would say `old_only`; the comparator compares "the engine acted on this
   head at any time". Test: `engine_acted_earlier_on_head_matches_old_request`.
4. **Scope leakage on the new reads** (`list_engine_actions`, `latest_engine_actions_for_task`,
   `engine_marks`, `list_shadow_diffs`, `shadow_diff_counts`). Test: one `pg_scope_matrix!`.
5. **Peer text on the Engine page** (reasons quote check names and logins). Test:
   `engine_activity_escapes_reasons` with `<b>` in a check name.

---

### Task 1: Store: decision log columns, marks and the shadow-diff table

**Files:**
- Create: `migrations/{sqlite,postgres}/202612100100_engine_decisions.sql`
- Modify: `src/store/engine.rs`, `src/store/mod.rs`, `src/store/{sqlite,postgres}/{engine,mod}.rs`,
  `src/store/metered.rs`, `tests/common/pausing_store.rs`, `src/store/scopes.rs`,
  `src/store/archive.rs`, `src/delivery/engine/shadow.rs` (prune loop)
- Test: `tests/store_engine.rs`, `tests/store_isolation/engine.rs`, `tests/pg_rls.rs`,
  `tests/store_scope.rs`, `tests/store_archive.rs`, `tests/common/archive_seed.rs`

**Interfaces (Produces, in `src/store/engine.rs`):**
- Migration: `engine_actions` gains `task_id TEXT`/`uuid` (nullable) and `credential TEXT`
  (nullable, a label such as `env:AXL_GITHUB_MERGE_TOKEN`, never token text); index
  `engine_actions_task (scope_id, task_id, last_seen_at)`. New table `engine_shadow_diffs`:
  `scope_id, id, forge, host, repo_path, number, head_sha, rule, task_id (nullable), verdict
  CHECK IN ('match','engine_only','old_only','mismatch'), engine_decision CHECK IN ('action','skip'),
  engine_reason, old_reason, engine_kind (nullable), old_kind (nullable), engine_action_id (nullable), first_seen_at, last_seen_at,
  seen_count`, `UNIQUE (scope_id, forge, host, repo_path, number, head_sha, rule)`, index
  `engine_shadow_diffs_seen (scope_id, last_seen_at)`.
- `pub enum DecisionKind { Action, Skip }`, `pub enum ActionMode { Shadow, Live }`,
  `pub enum ActionOutcome { Pending, Done, Failed, Skipped }`,
  `pub enum ShadowVerdict { Match, EngineOnly, OldOnly }`: `as_str`, `FromStr`, words above
  (`pending` = decided, not sent).
- `pub struct EngineActionWrite<'a> { key: &'a PrKey, head_sha: &'a str, rule: &'a str,
  task_id: Option<Uuid>, decision: DecisionKind, action_kind: Option<&'a str>,
  idempotency_key: Option<&'a str>, reason: &'a str, mode: ActionMode, outcome: ActionOutcome,
  error_class: Option<&'a str>, credential: Option<&'a str>, detail: &'a serde_json::Value,
  now: OffsetDateTime }`
- `pub struct EngineAction { id, key, head_sha, rule, task_id, decision, action_kind,
  idempotency_key, reason, mode, outcome, error_class, credential, detail, first_seen_at,
  last_seen_at, seen_count: i64, finished_at }`
- `pub struct EngineActionFilter { repo_path, number, head_sha, rule, outcome, credential:
  Option<String/i64>, task_id: Option<Uuid>, limit: u32 }` (`Default`; `ENGINE_ACTIONS_LIMIT = 200`).
- `pub struct EngineMarkWrite<'a> { key, head_sha, rule, detail, now }`,
  `pub struct EngineMark { key, head_sha, rule, detail, created_at }`.
- `pub struct ShadowDiffWrite<'a> { key, head_sha, rule, task_id, verdict, engine_decision,
  engine_reason, old_reason, engine_action_id: Option<Uuid>, now }`,
  `pub struct ShadowDiff { id, key, head_sha, rule, task_id, verdict, engine_decision,
  engine_reason, old_reason, engine_action_id, first_seen_at, last_seen_at, seen_count }`,
  `pub struct ShadowDiffFilter { verdict: Option<ShadowVerdict>, repo_path, rule, limit }`,
  `pub struct ShadowCounts { matches: i64, engine_only: i64, old_only: i64, mismatch: i64 }`.
- `EnginePruned` gains `pub shadow_diffs: u64`.
- Trait methods:
  - `record_engine_action(&EngineActionWrite) -> StoreResult<EngineAction>`: in one write
    transaction, reads the newest row for (key, head, rule); when its `(decision,
    action_kind, idempotency_key, reason, mode, outcome, error_class, credential)` equal the
    write's, sets `last_seen_at = now`, `seen_count + 1` and returns it; otherwise inserts a
    new row (`finished_at = now` unless outcome is `pending`).
  - `engine_action_done(idempotency_key: &str) -> StoreResult<bool>`: a row with that key
    and outcome `done` exists.
  - `list_engine_actions(&EngineActionFilter) -> StoreResult<Vec<EngineAction>>`: newest
    `last_seen_at` first, `limit` capped at 500; `repo_path` matches exactly.
  - `latest_engine_actions_for_task(task: Uuid) -> StoreResult<Vec<EngineAction>>`: the
    newest row per (number, rule) for the task, ordered by number, rule.
  - `put_engine_mark(&EngineMarkWrite) -> StoreResult<bool>`: insert, ignore a duplicate
    (key, head, rule); `engine_marks(key: &PrKey) -> StoreResult<Vec<EngineMark>>` oldest first.
  - `upsert_shadow_diff(&ShadowDiffWrite) -> StoreResult<ShadowDiff>`: one row per (key,
    head, rule); a write with the same verdict and both reasons bumps `last_seen_at` and
    `seen_count`; a changed one replaces verdict, reasons, decision and action id and sets
    `seen_count = 1`.
  - `list_shadow_diffs(&ShadowDiffFilter) -> StoreResult<Vec<ShadowDiff>>` newest first;
    `shadow_diff_counts() -> StoreResult<ShadowCounts>`.
  - `prune_engine_log` also deletes up to `batch` `engine_shadow_diffs` with
    `last_seen_at < before`; `ShadowEngine::prune_once` loops while any of the three is a full batch.

- [ ] **Step 1: Failing store tests** (`tests/store_engine.rs`, `store_matrix!`):
  `record_engine_action_repeats_bump_count` (same write twice → one row, `seen_count == 2`,
  `last_seen_at` the second time; a changed reason → a second row);
  `engine_action_filters` (rows on two repos, rules, outcomes, credentials → each filter
  narrows; `task_id` filter);
  `latest_engine_actions_for_task_one_per_rule` (two rows for `ci_note` on PR 7, one
  `review_round` → two rows, the newer `ci_note`);
  `engine_action_done_by_key` (pending → false, done → true);
  `engine_marks_put_once_and_list`;
  `shadow_diff_upsert_and_counts` (insert engine_only → same again bumps → change to match
  resets count; counts `{1 match}`; filter by verdict);
  `prune_engine_log_prunes_shadow_diffs`.
  Isolation: `pg_scope_matrix!(scope_isolation_engine_decisions, …)`: A writes an action, a
  mark and a diff; B's five reads return nothing.
- [ ] **Step 2:** `cargo test --test store_engine` fails to compile.
- [ ] **Step 3:** Migration, types, both backends, delegates, `PURGE_ORDER` (54,
  `engine_shadow_diffs` beside `engine_marks`), archive `TableSpec` (`Skipped`: "operational
  log, rebuilt by the next shadow pass"), the engine_marks spec text ("marks move with DE 7's
  backfill; empty in shadow"), counts 54 in `pg_rls.rs` and `store_scope.rs`, the `LATER`
  list and an `engine_shadow_diffs` seed row.
- [ ] **Step 4:** `cargo test --test store_engine --test migrations --test store_scope --test sqlite_scope_lint --test store_archive --test engine_shadow`
  pass; pg: `--features pg-tests --test store_engine --test store_isolation --test pg_rls --test store_scope --test store_archive`.
- [ ] **Step 5:** Commit `feat: store engine decisions, marks and shadow diffs`.

### Task 2: Review comment counts in the snapshot

**Files:** Modify `src/delivery/engine/model.rs` (`Review.comments: Option<i64>`,
`#[serde(default)]`), `src/delivery/engine/github/query.rs` (`latestReviews … comments { totalCount }`),
`src/delivery/engine/github/map.rs`. Test: unit tests in `map.rs` and `model.rs`.

- [ ] **Step 1:** Test `reviews_carry_comment_counts` (a node with `comments.totalCount 2` →
  `Some(2)`; none → `None`) and `old_snapshot_without_comment_count_decodes`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --lib engine` passes.
- [ ] **Step 5:** Commit `feat: read review comment counts into engine snapshots`.

### Task 3: The `ReviewService` seam and the Codex adapter

**Files:** Create `src/delivery/engine/review.rs`; modify `src/delivery/engine/mod.rs`.
Test: unit tests in `review.rs`.

**Interfaces (Produces):**
- `pub struct ReviewRound { pub sha: String /* lowercase, maybe a prefix */, pub clean: bool, pub at: Option<OffsetDateTime> }`
- `pub trait ReviewService: Send + Sync { fn id(&self) -> &'static str; fn name(&self) -> &'static str;
  fn is_reviewer(&self, p: &Person) -> bool; fn rounds(&self, s: &PrSnapshot) -> Vec<ReviewRound>;
  fn is_request(&self, body: &str) -> bool; fn request_body(&self) -> String;
  fn is_cap_note(&self, body: &str) -> bool; fn finding(&self, c: &Comment) -> Option<Severity>; }`
- `pub fn reviewed(rounds: &[ReviewRound], sha: &str) -> bool` (prefix either way, any case);
  `pub fn merge_rounds(rounds, extra_commits: &[String]) -> usize` (distinct commits).
- `pub struct Codex;` reusing `findings::{is_codex, is_review_request, severity_badge}`,
  `auto_complete::receipts`, `review_rounds::{REQUEST_MARKER, CAP_MARKER}`. Rounds: each
  Codex review with a `head_sha` (clean when `comments == Some(0)`), and each bot comment's
  receipts (clean unless a summary says findings, or, when it does not say, a Codex review
  with comments is on that commit); a commit seen twice is one round, clean only if every
  sighting is; sorted by `at`.

- [ ] **Step 1:** Tests `codex_rounds_from_review_and_receipt`, `codex_round_with_comments_is_not_clean`,
  `codex_request_and_cap_markers`, `codex_finding_needs_codex_and_badge`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --lib engine::review` passes.
- [ ] **Step 5:** Commit `feat: add the review service seam with a Codex adapter`.

### Task 4: The pure decider and the first three rules

**Files:** Create `src/delivery/engine/decide/{mod,ci_note,findings_note,review_round}.rs`.
Test: unit tests in each file, plus `decide/mod.rs`.

**Interfaces (Produces, `decide/mod.rs`):**
- `pub enum RuleId { CiNote, FindingsNote, ReviewRound }` (`as_str`), `pub const RULES: [RuleId; 3]`.
- `pub enum ActionKind { NoteCiFailing { failing: Vec<String> }, NoteFindings { items: usize,
  changes_requested: bool }, RequestReview { service: &'static str, round: i64 },
  NoteReviewWanted { round: i64 }, NoteReviewCap { rounds: i64, max: i64 } }` with
  `word() -> &'static str` (the action-kind words) and `detail() -> serde_json::Value`.
- `pub struct Action { pub rule: RuleId, pub kind: ActionKind, pub idempotency_key: String, pub reason: String }`
- `pub enum Decision { Act(Action), Skip { rule: RuleId, reason: String } }` with `rule()`, `reason()`.
- `pub struct TaskLink { pub task_id: Uuid, pub status: TaskStatus }`
- `pub struct RuleContext<'a> { pub task: Option<TaskLink>, pub review_max_rounds: i64,
  pub review_timeout: time::Duration /* REVIEW_REQUEST_TIMEOUT = 30 min */, pub can_write: bool,
  pub reviewer: &'a dyn ReviewService }`
- `pub fn decide(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext, now: OffsetDateTime) -> Vec<Decision>`
  calls each rule in `RULES` order; common skips first (no in-flight task linked; PR not open).
- Marks used: rule `review_round` mark details `{"reviewed_head", "patch_hash"}` (carry) and
  `{"codex_commits": [...]}` (round history), `{"requested_head", "at"}` (a request Axle sent).
- Idempotency keys: `ci_note:{repo}#{n}@{head}`, `findings_note:{repo}#{n}:{fnv64 of sorted
  item ids}`, `review_round:{repo}#{n}@{head}:{kind}` plus `:after:{unix}` of the timed-out
  request it repeats.

Rules (each a `pub fn rule(s, marks, ctx, now) -> Decision`):
- **ci_note:** Act `NoteCiFailing` (up to 5 failing check names) when the rollup is `failing`;
  else Skip "CI is {word} on head {short}".
- **findings_note:** items = unresolved, not outdated threads whose first comment is not the
  PR author's, plus `changes_requested` reviews by someone other than the author; Act when
  any, else Skip ("no open review feedback" with the resolved count).
- **review_round:** ported from `review_rounds::decide`: Skip for draft, CI failing, reviewer
  reviewed the head (`"{name} reviewed head {short}"`), no round yet (`"waiting for {name}'s
  first round; round 1 is its own"`), carried forward (mark's patch hash equals the
  snapshot's), last round clean, threads not settled (incomplete or open), a request pending
  (a request comment, or a `requested_head` mark for this head, newer than the last round and
  younger than `review_timeout`); at `review_max_rounds`: Act `NoteReviewCap` when
  `can_write` and no cap note in the conversation, else Skip naming why; else Act
  `RequestReview { round }` with `can_write`, `NoteReviewWanted` without. A timed-out request
  is acted on again with the reason "request at {time} unanswered after 30m".

- [ ] **Step 1:** Tests: `decide_returns_one_decision_per_rule` (open/merged/draft/unlinked/empty),
  `ci_note_acts_on_failing_with_names`, `ci_note_skips_passing`,
  `findings_note_ignores_author_and_resolved`, `findings_key_changes_with_items`,
  `review_round_requests_after_settled_findings`, `review_round_waits_for_first_round`,
  `review_round_skips_pending_request_then_retries_after_timeout`,
  `review_round_caps_and_skips_after_cap_note`, `review_round_wanted_without_write`,
  `review_round_carries_rebase_only_head`, `review_round_ignores_task_status` (claimed,
  delivering, blocked all decide the same).
- [ ] **Step 2–4:** Fail, implement, `cargo test --lib engine::decide` passes.
- [ ] **Step 5:** Commit `feat: decide CI notes, findings notes and review rounds in pure rules`.

### Task 5: The record-only executor

**Files:** Create `src/delivery/engine/execute.rs`. Test: `tests/engine_decide.rs` (new
binary, `#[macro_use] mod common;`).

**Interfaces (Produces):**
- `pub struct Executor { store: Arc<dyn Store>, locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> }`,
  `Executor::shadow(store)`.
- `pub struct PrDecisions<'a> { key: &'a PrKey, head_sha: &'a str, task_id: Option<Uuid>,
  credential: Option<&'a str>, decisions: &'a [Decision] }`
- `pub async fn record(&self, d: &PrDecisions<'_>, now) -> StoreResult<Vec<EngineAction>>`:
  holds the repo's lock (`forge/host/repo_path`); per decision: Skip → outcome `skipped`;
  Act whose key `engine_action_done` → outcome `skipped`, reason "already done ({key})";
  else outcome `pending`, mode `shadow`. Never calls a forge.

- [ ] **Step 1:** `store_matrix!(executor_records_each_decision_once, …)`: three runs of the
  same decisions → 3 rows, each `seen_count 3`; a changed decision → one new row;
  `executor_skips_done_keys` (a `done` row with the key → `skipped`, "already done").
- [ ] **Step 2–4:** Fail, implement, `cargo test --test engine_decide` passes.
- [ ] **Step 5:** Commit `feat: record engine decisions per repo in shadow mode`.

### Task 6: The comparator

**Files:** Create `src/delivery/engine/compare.rs`. Test: unit tests there.

**Interfaces (Produces):**
- `pub const SHADOW_WINDOW: time::Duration = 15 min`.
- `pub struct EngineSide { pub acted: bool, pub reason: String, pub decision: DecisionKind,
  pub action_id: Option<Uuid>, pub first_seen: OffsetDateTime }` from
  `pub fn engine_side(rows: &[EngineAction]) -> Option<EngineSide>` (rows of one PR, head,
  rule: the first `action` row if any, else the newest row).
- `pub struct OldSide { pub acted: bool, pub reason: String, pub at: Option<OffsetDateTime> }`.
- `pub fn old_side(rule: RuleId, pr: &TaskPr, thread: &[Message], head: &str,
  since: OffsetDateTime) -> OldSide`: `ci_note`: a note whose subject is `CI failing on PR #{n}`
  (then end or a space) created at or after `since`; `findings_note`: `New review comments on
  PR #{n}` or `Changes requested on PR #{n}` at or after `since`; `review_round`:
  `review_marks.requested_head`, `wanted_head` equal to the head, or `cap_noted`. Each reason
  names what was found or "no … since {time}".
- `pub fn verdict(e: &EngineSide, o: &OldSide, now) -> Option<ShadowVerdict>`: both acted with the same kind (or the old kind unknown), or both not → `Match`; both acted
  with different kinds → `Mismatch` at once (both kinds and reasons kept); engine only → `EngineOnly` once `now >= e.first_seen + SHADOW_WINDOW`
  (else `None`, still waiting); old only → `OldOnly` once `now >= (o.at or e.first_seen) + SHADOW_WINDOW`.
  `since` passed to `old_side` is `e.first_seen - SHADOW_WINDOW`.

- [ ] **Step 1:** Tests `both_acted_is_match`, `both_skipped_with_reasons_is_match`,
  `engine_only_waits_for_window`, `old_only_after_window`,
  `engine_acted_earlier_on_head_matches_old_request`, `ci_subject_does_not_match_longer_number`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --lib engine::compare` passes.
- [ ] **Step 5:** Commit `feat: compare engine decisions with the old poller's actions`.

### Task 7: The rule pass in the shadow tick

**Files:** Create `src/delivery/engine/rules.rs`; modify `src/delivery/engine/shadow.rs`.
Test: `tests/engine_decide.rs`, `tests/engine_shadow.rs` (`shadow_tick_writes_only_snapshots`
gains `engine_actions` and `engine_shadow_diffs` in its allowed list).

**Interfaces (Produces):**
- `pub struct RulePass { store, clock, host: String, write: Option<Arc<dyn GithubCredentials>>,
  reviewer: Arc<dyn ReviewService>, executor: Executor, log: LogSink }`,
  `RulePass::new(...)`, `pub async fn run(&self) -> PassReport { prs, decisions, diffs }`.
- Per `delivery_in_flight()` row with a number and a stored snapshot (key `github/{host}/{RepoRef}`):
  settings `effective(project).review_max_rounds()`; `can_write` and `credential` from
  `write.source_for(repo, TokenPurpose::Merge)` (label; `None` → no write); in-memory marks =
  stored `engine_marks` + the task PR's `review_marks` as virtual marks (`codex_commits`;
  `diff_head`/`diff_hash`), the step-7 backfill read without writing; `decide`;
  `executor.record`; then per rule `engine_side` over `list_engine_actions` for (repo, n,
  head, rule), `old_side` with `task_thread`, `verdict`, `upsert_shadow_diff` when `Some`.
- `ShadowEngine` builds a `RulePass` (write provider `ByPurpose(github)`, reviewer `Codex`)
  and runs it after each drain; `ShadowReport` gains `decided: usize`.

- [ ] **Step 1:** Tests in `tests/engine_decide.rs`: `pass_records_ci_note_for_linked_failing_pr`
  (seed a task with a PR, a snapshot with failing CI → an `engine_actions` row `note_ci_failing`
  pending shadow, credential `None` without a merge token); `pass_matches_old_ci_note` (the old
  note in the thread → one `match` diff after the window); `pass_writes_no_message_or_mark`
  (thread and marks unchanged); `pass_skips_prs_without_snapshot`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --test engine_decide --test engine_shadow` passes.
- [ ] **Step 5:** Docs: `docs/delivery.md` shadow decisions section; `docs/configuration.md`
  `AXL_ENGINE_SHADOW` and `AXL_ENGINE_LOG_RETENTION_DAYS` wording. Commit
  `feat: run the first engine rules in shadow and compare them`.

### Task 8: The Engine page (Activity and Shadow tabs)

**Files:** Create `src/ui/engine.rs`, `templates/engine.html`, `templates/_engine_activity.html`,
`templates/_engine_shadow.html`, `tests/ui/engine.rs`; modify `src/ui/mod.rs`,
`templates/base.html` (nav after Metrics), `static/app.css` (an `/* Engine page */` block),
`tests/ui/main.rs` (`mod engine;`), `docs/web-ui.md`.

**Interfaces (Produces):**
- `const ENGINE_TABS: &[(&str, &str, &str)] = &[("activity", "Activity", "/ui/engine/activity"),
  ("shadow", "Shadow", "/ui/engine/shadow")];` the strip renders when `ENGINE_TABS.len() > 1`
  with `aria-current="page"` on the active one. DE 1b prepends `("health", "Health", "/ui/engine")`.
- Routes: `GET /ui/engine` → `engine::engine_page` (the first tab: Activity until DE 1b),
  `GET /ui/engine/activity` → `engine::activity_page`, `GET /ui/engine/shadow` →
  `engine::shadow_page`; all `nav: "engine"`, theme from settings, `pulse: None`.
- Activity: `Query<ActivityQuery { repo, pr, rule, outcome, credential }>` (empty strings are
  none; a non-numeric `pr` → 400 "PR must be a number."); filters form; table columns Last
  seen, PR, Head, Rule, Decision ("Action: request_review" / "Skip"), Reason, Outcome (chip
  word; `pending` shows "not sent (shadow)"), Credential (mono, "none"), Seen (count). Empty:
  "No engine decisions yet. They appear once the shadow engine has a snapshot of an in-flight PR."
- Shadow: `Query<ShadowQuery { verdict, repo, rule }>`; `.counters` "Match", "Both acted, differently",
  "Engine only", "Old only"; `.segmented` links per verdict; table PR, Head, Rule, Verdict chip, Engine
  (decision and reason), Old poller (reason), Last seen. Bad verdict → 400.

- [ ] **Step 1:** Tests: `engine_page_needs_sign_in_and_sits_in_the_nav`,
  `engine_tabs_mark_the_current_one`, `engine_activity_lists_and_filters`,
  `engine_activity_escapes_reasons`, `engine_activity_rejects_bad_pr`,
  `engine_shadow_shows_counts_and_both_reasons`, `engine_shadow_rejects_bad_verdict`,
  `engine_pages_are_empty_safe`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --test ui` passes.
- [ ] **Step 5:** `docs/web-ui.md` `## Engine`; commit `feat: add the Engine page with Activity and Shadow tabs`.

### Task 9: "What Axle did and why" on the task page

**Files:** Modify `src/ui/task_page.rs`, `templates/task.html`, `docs/web-ui.md`.
Test: `tests/ui/engine.rs`.

- Per PR in the task's PR list, the newest decision per rule from
  `latest_engine_actions_for_task(task)`: a small table (Rule, Decision, Reason, Outcome, Last
  seen), titled "What Axle did and why"; hidden when the task has no rows.
- [ ] **Step 1:** Test `task_page_shows_what_axle_did_and_why` (one row per rule, newest
  wins) and `task_page_hides_engine_section_without_rows`.
- [ ] **Step 2–4:** Fail, implement, `cargo test --test ui` passes.
- [ ] **Step 5:** Commit `feat: show the engine's latest decisions on the task page`.

### Task 10: Whole-branch verification and local review

- [ ] `cargo fmt --check`; `cargo clippy --all-targets --features pg-tests -- -D warnings`.
- [ ] `cargo test` (SQLite); pg variants of `engine_*`, `store_engine`, `store_isolation`,
  `pg_rls`, `store_scope`, `store_archive`, `ui`.
- [ ] `codex review --base origin/feat/axl-e7219cdc-credentials`, up to two rounds; fix P1/P2.

## Calls made (builder)

1. **`decide` signature.** `decide(snapshot, marks, ctx, now)`: the owner's "settings" is a
   `RuleContext` that also carries the linked task (id and status), whether a write
   credential exists, and the review service; "clock" is a `now` value so the function stays pure.
2. **Shadow outcome word.** A shadow action is recorded `pending` (decided, not sent) and the
   UI says "not sent (shadow)"; skips are `skipped`. `done`/`failed` stay for live mode (DE 7).
3. **Where decisions run.** One `RulePass` per shadow tick over in-flight PRs with a stored
   snapshot, not only PRs just observed, so timeouts (a request unanswered after 30 min) fire
   without a new read. Identical decisions only bump `seen_count`, so the log stays small.
4. **Virtual marks in shadow.** Carry-forward and round history need facts GitHub cannot give
   back (the reviewed head's patch hash; commits Codex reviewed beyond the last 50 comments).
   The pass reads them from the old poller's `task_prs.review_marks` in memory, the same data
   DE 7 backfills into `engine_marks`. The pending request mark is not read from there: the
   engine proves pending from the snapshot's conversation, so a request the old poller sent
   does not hide the engine's own decision.
5. **Comparator equivalence.** Per (PR, head, rule): "the engine acted on this head at any
   time" vs "the old poller acted": CI and findings by the old poller's note subjects in the
   task thread within the window; review rounds by `requested_head`, `wanted_head` or
   `cap_noted`. Window 15 min; a one-sided result is written only after it passes. Both
   acted with different action kinds is `mismatch` ("both acted, differently"), written at once
   with both kinds and reasons; it is not folded into engine-only, which would hide that the old
   poller acted.
6. **Findings without cursors.** The engine names the open feedback set (unresolved threads
   not opened by the PR author, plus change requests); its idempotency key is a hash of the
   item ids, so a new comment is a new decision. The old poller's per-comment cursors are
   Axle-side state and are not ported.
7. **Review request timeout** is a constant (30 min) for now; a setting can follow at cutover.
8. **Review comment counts** are added to the snapshot (`Review.comments`), per call 10, to
   tell a clean Codex round from one with findings without the old REST reads.
9. **Credential column.** `engine_actions.credential` is the write credential the action
   would use (`source_for(repo, Merge)` label), so Activity filters by it; skips record it too.
10. **Task link column.** `engine_actions.task_id` lets the task page read its rows without
    knowing the forge host.
11. **Engine page shell for DE 1b.** `/ui/engine` shows the first tab (Activity) until DE 1b
    prepends Health; module, template, nav and tab-constant names follow the DE 1b plan.
