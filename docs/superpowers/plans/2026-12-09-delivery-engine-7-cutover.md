# Delivery engine 7/8: per-rule cutover and marks backfill — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the owner hand each delivery rule from the old poller to the engine, one rule at a
time, with exactly one system acting per rule, no repeated note or review request across a
switch, and a kill switch back to the poller.

**Architecture:** One shared lookup (`delivery::engine::owners::Cutover`) turns the
`delivery.engine_rules` setting, the kill switch and "is the engine running" into an owner per
(project, rule). The old poller asks it at each action site and skips only the action. The
engine's executor asks it per decision: shadow rules are recorded as today; engine rules are
claimed in a new per-scope send ledger (`engine_sends`), performed through the same
`DeliveryService` calls the poller uses (or engine-composed notes where the poller's call is
tied to its cursors), and finished with an outcome. Before acting, the engine backfills that
PR's marks from the poller's stored state and seeds "already sent" ledger rows for actions the
poller evidently did.

**Tech Stack:** Rust, axum/askama UI, sqlx (SQLite + Postgres).

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md` (§5, §8, "Calls made
after the builder review" 6 and 7).

## Global Constraints

- Default settings change nothing: every built-in rule is `poller`, the engine records only,
  and all existing poller, merge and UI tests pass unchanged.
- Setting key `delivery.engine_rules`; values per rule: `poller`, `shadow`, `engine`.
- Kill switch: `AXL_ENGINE_RULES_FORCE_POLLER=1`.
- Migration `202612100140_engine_sends.sql` in both dirs; scoped-table count 56 → 57.
- New store behaviour gets `store_matrix!` tests; new store methods follow the AGENTS.md
  checklist (trait, shared types, both backends, delegates, `metered.rs`, `pausing_store.rs`).
- No token text in any log, row or error (`CredentialSource::label()` only).
- UI: labelled owner words, never colour alone (DESIGN.md, PRODUCT.md).

## Calls (mine, for the owner to check)

1. **`shadow` on a built-in rule behaves as `poller`** (the poller acts, the engine records):
   switching a built-in rule off entirely is not offered. `poller` on a custom rule (no
   poller counterpart) behaves as `shadow`. Custom rules default to `shadow`.
2. **The engine must be running** (`AXL_ENGINE_SHADOW=1` and a GitHub source) for any rule to
   resolve to `engine`; otherwise every rule resolves to the poller, so flipping the setting
   on a server without the engine can never leave a rule unowned.
3. **The setting is per project** (a project's value replaces the defaults' map as a whole),
   so one project can be cut over first.
4. **Switch grace:** the engine acts for a (project, rule) only once it has seen that rule set
   to `engine` for `SWITCH_GRACE` = max(2 × `AXL_GITHUB_POLL_SECS`, 2 min); before that it
   records "switching" in shadow. This covers a poller cycle that read the old value. The
   other direction needs none: the poller keeps every observation (CI state, review cursors,
   conflict episodes, review marks) while the engine owns a rule, so it resumes from them.
5. **Send ledger:** `engine_sends` (scoped, unique `(scope_id, send_key)`), `send_key` = the
   action's idempotency key, which already names the task for every task-scoped action
   (`decide` adds it); a forge write about the PR alone stays sent once per PR. The task is
   the row's own `task_id` column. A claim is one guarded statement; a stale `sending` row
   (lease expired: a crash between the action and its record) is re-claimed with the
   previous claim time, and every perform path is idempotent on its own guard (per-head CI
   events, review marks, guarded transitions and stage moves, note-subject checks since the
   claim). Failures back off 1, 2, 4 … min (max 60) and give up after 6 attempts. Sends are
   not pruned in this step.
6. **Effects:** CI and findings notes, the conflict note and the retarget note are composed
   by the engine from its snapshot (the poller's calls are tied to its CI-change and cursor
   bookkeeping); review requests, the cap note and the "round wanted" note use the poller's
   `request_round`, `note_review_cap`, `review_round_wanted`; completions and reopen use the
   poller's guarded `system_complete` / `reopen` paths; stage moves use the same guarded
   `advance_stage`. The retarget guidance is the simple restack line (the engine does not
   read merge-commit parents).
7. **Poller skips per rule:** `ci_note` (note and wake only; CI state is still written),
   `findings_note` (note and wake; cursors and findings still recorded), `review_round`
   (request, wanted note, cap comment; patch-hash and cap marks still written),
   `stack_retarget` (the PATCH and its note, including the "GitHub retargeted it" note;
   snapshot bookkeeping kept), `conflict_note` (note and wake; the episode event is kept),
   `auto_complete` (clean completion, reopen and merge completion; a skipped verdict is not
   remembered, so switching back resumes at once), `stage_merged`, `release_stage`,
   `deploy_stage` (that project's release/tag/deployment pass). The restack note (parent
   force-pushed) has no engine rule and stays with the poller.
8. **Backfill** runs for a PR right before the engine first acts on it for an engine rule
   (and is idempotent, so every pass may run it) and once at engine start for every
   in-flight PR whose rules resolve to `engine`. It writes the poller's review marks into
   `engine_marks` (`codex_commits`, `diff_head`/`diff_hash`, `requested_head`) and seeds a
   `sent` ledger row for each engine action whose effect the poller evidently already made
   (the comparator's `old_side` evidence, tightened for findings: a poller feedback note at or
   after the newest open item).

## Review Focus

1. A rule flipped while a poller cycle is mid-flight → no double note (grace; test in Task 5).
2. Crash after a send, before its record → no second note on restart (stale-lease re-claim
   with `resumed_from`; test in Task 5).
3. Engine not running but a rule set to `engine` → the poller still acts (test in Task 1).
4. One failing action (credential error) → the other actions of the PR and other PRs still
   run, and the error class is named (test in Task 5).
5. Same idempotency key in two scopes → independent ledger rows (store test in Task 2).

---

### Task 1: The owner lookup, the setting and the kill switch

**Files:** Create `src/delivery/engine/owners.rs`; modify `src/delivery/engine/mod.rs`,
`src/settings.rs` (new `Kind::EngineRules`, key spec, `engine_rules()` reader),
`src/ui/settings.rs` (text, field, form value), `src/config.rs`
(`engine_rules_force_poller`), `src/service/delivery.rs` (holds `Arc<Cutover>`,
`poller_acts`). Test: unit tests in `owners.rs` and `settings.rs`; `tests/engine_cutover.rs`.

**Interfaces (produces):**
- `pub enum Owner { Poller, Shadow, Engine }` with `as_str()` / `FromStr` (`poller`, `shadow`, `engine`).
- `pub const BUILTIN_RULES: [&str; 9]`; `pub fn has_poller(rule: &str) -> bool`.
- `pub struct Cutover` (`new(force_poller: bool)`, `set_engine_running(bool)`, `engine_running()`,
  `force_poller()`, `owner(&self, e: &Effective, rule: &str) -> Owner`,
  `async owner_for(&self, store: &dyn Store, project: ProjectId, rule: &str) -> StoreResult<Owner>`,
  `why(&self, e, rule) -> String`).
- `Effective::engine_rules() -> BTreeMap<String, String>`.
- `DeliveryService::cutover() -> &Arc<Cutover>`, `with_cutover(Arc<Cutover>)`,
  `async poller_acts(&self, project: ProjectId, rule: &str) -> Result<bool, DeliveryError>`
  (true without any read while the engine is not running).

- [ ] Tests: `owner_defaults_poller_for_builtins_and_shadow_for_custom`,
  `engine_needs_a_running_engine`, `kill_switch_forces_poller`, `shadow_on_builtin_is_poller`,
  `engine_rules_validation` (rejects unknown words, bad rule ids, > 64 entries).
- [ ] Run, see them fail; implement; run, pass; commit `feat: add the delivery.engine_rules setting and the rule owner lookup`.

### Task 2: The send ledger (store)

**Files:** migrations `202612100140_engine_sends.sql` (both); `src/store/engine.rs` (types);
`src/store/mod.rs`; `src/store/{sqlite,postgres}/engine.rs` + `mod.rs`; `src/store/metered.rs`;
`src/store/scopes.rs` (`PURGE_ORDER`); `tests/common/pausing_store.rs`; scoped-table counts in
`tests/store_scope.rs`, `tests/pg_rls.rs`. Test: `tests/store_engine_sends.rs`.

**Interfaces (produces):** `SendState { Sending, Sent, Skipped, Failed }`; `EngineSend` row;
`EngineSendClaim<'a> { key, head_sha, rule, action_kind, task_id, send_key, lease, max_attempts, now }`;
`SendClaim { Claimed { attempt, resumed_from }, Finished(EngineSend), Busy(EngineSend), Waiting(EngineSend), GaveUp(EngineSend) }`;
`EngineSendFinish<'a> { send_key, attempt, state, error_class, reason, next_attempt_at, now }`;
`EngineSendSeed<'a> { key, head_sha, rule, action_kind, task_id, send_key, reason, now }`.
Store: `claim_engine_send`, `finish_engine_send -> bool`, `seed_engine_send -> bool`,
`engine_send(send_key) -> Option<EngineSend>`.

- [ ] `store_matrix!` tests: `send_claims_once`, `send_backoff_and_give_up`,
  `send_stale_lease_is_reclaimed_with_previous_claim`, `send_seed_is_idempotent_and_blocks_claim`,
  `send_finish_is_guarded_by_attempt`; scope isolation in `tests/store_scope.rs` style
  (`send_keys_are_per_scope`).
- [ ] Fail, implement, pass, commit `feat: add the engine send ledger`.

### Task 3: Per-rule skips in the old poller

**Files:** `src/service/delivery/github.rs` (`apply_ci`, `apply_reviews`, `settle_merge`),
`src/service/delivery/conflict.rs`, `src/service/delivery/auto_complete.rs`
(`apply_stack_verdict`), `src/delivery/github/poller.rs` (`review_round`,
`retarget_merged_children`), `src/delivery/github/poller/{releases,deploys}.rs`. Test:
`tests/engine_cutover.rs` (poller fixture copied from `tests/github_auto_complete.rs`).

- [ ] Tests (engine marked running, rule set to `engine` for the project): `poller_skips_ci_note`,
  `poller_skips_findings_note`, `poller_skips_review_request`, `poller_skips_conflict_note`,
  `poller_skips_clean_completion`, `poller_skips_merge_completion_and_stage`; each also asserts
  the default (and the kill switch, and switching back) acts as before.
- [ ] Fail, implement (call `poller_acts` at the site; skip only the action), pass, commit
  `feat: skip a rule's action in the old poller once the engine owns it`.

### Task 4: Engine effects (performing actions)

**Files:** create `src/service/delivery/engine_effects.rs`, `src/delivery/engine/perform.rs`.

**Interfaces (produces):** `trait Performer { async fn perform(&self, a: &Action, t: &PerformTarget<'_>) -> Performed }`;
`PerformTarget<'a> { key, head_sha, task: &Task, pr: &TaskPr, snapshot: &PrSnapshot, resumed_from: Option<OffsetDateTime> }`;
`Performed { Sent(String), Skipped(String), Failed { class: String, message: String, retry: bool } }`;
`ServicePerformer::new(delivery, write: Option<Arc<GithubClient>>, handlers)`;
`gh_class(&GhError) -> String` (credential errors keep `CredentialError::class()`).

- [ ] Tests in `tests/engine_cutover.rs`: `engine_effect_ci_note_once`, `engine_effect_findings_note`,
  `engine_effect_conflict_note`, `engine_effect_completes_and_reopens`, `engine_effect_stage_merged`,
  `engine_effect_review_request_uses_the_review_mark` (stub GitHub), `engine_effect_no_write_credential_is_named`.
- [ ] Fail, implement, pass, commit `feat: perform engine actions through the delivery service`.

### Task 5: The live executor and the rule pass

**Files:** `src/delivery/engine/execute.rs` (`Executor::live`, `run`), `src/delivery/engine/rules.rs`
(resolve owners per PR, build `PerformTarget`, grace), `src/delivery/engine/shadow.rs` (wire the
performer and `state.delivery.cutover()`; mark the engine running).

- [ ] Per-rule table test `executor_per_rule_cutover` over all nine built-in rules and one
  custom rule: default → shadow row, nothing performed; `engine` → performed once, `live`/`done`;
  repeat → not performed again; back to `poller` → shadow; kill switch → shadow.
- [ ] `executor_grace_waits_after_a_switch`, `executor_failure_backs_off_and_names_the_class`,
  `executor_one_failure_does_not_stop_the_rest`, `executor_resumes_a_stale_send_without_resending`.
- [ ] Fail, implement, pass, commit `feat: run engine-owned rules for real`.

### Task 6: Marks backfill

**Files:** create `src/delivery/engine/backfill.rs`; call it from `rules.rs` before acting and
from `ShadowEngine::run` at start.

- [ ] Tests: `backfill_prevents_a_second_review_request`, `backfill_prevents_a_second_ci_note`,
  `backfill_prevents_a_second_findings_note`, `backfill_prevents_a_second_conflict_note`,
  `backfill_is_idempotent`, `backfill_at_start_for_engine_rules`.
- [ ] Fail, implement, pass, commit `feat: backfill engine marks from the old poller's state`.

### Task 7: UI and docs

**Files:** `src/ui/engine.rs` + `templates/engine*.html` (an "Owners" table: rule, label,
owner word, why), `docs/delivery.md` (cutover runbook), `docs/configuration.md`,
`docs/web-ui.md`. Test: `tests/ui/engine.rs` (`engine_page_lists_rule_owners`),
settings page lists `delivery.engine_rules`.

- [ ] Fail, implement, pass, commit `feat: show each rule's owner on the Engine page` and
  `docs: delivery engine cutover runbook`.
