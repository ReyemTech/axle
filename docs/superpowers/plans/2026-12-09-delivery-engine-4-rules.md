# Delivery engine DE 4/8: an open rule set and the remaining rules (shadow). Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine's rule set becomes open (a `Rule` trait, a `RuleRegistry`, custom
action kinds with `ActionHandler`s, attached through `AppState`), the three DE 3/8 rules
move onto it, and six more rules run in shadow beside the old poller: stack retarget,
conflict note, auto-complete and reopen, Merged, Released and Deployed. Each records an
action or a skip with its reason on every run and is compared with what the old poller did.

**Architecture:** `decide` iterates a `RuleRegistry` of `Arc<dyn Rule>`; each rule is pure
over the snapshot, the PR's marks, a `RuleContext` (task, stage, settings, the task's stack,
the PR's stacked parents, the project's delivery settings, embedder extensions) and the time.
Release and deployment facts are read by the observer (new `Forge` methods) into the merged
PR's snapshot (`PrSnapshot::delivery`), so the release rules stay pure. The comparator learns
each new rule's old-poller evidence (thread notes, task events, task stages). Tasks that just
left the poller's in-flight set (done, or at the last stage) are decided and compared for
two shadow windows more, so a fast old-poller action is not hidden.

**Tech Stack:** Rust 2024, axum, askama, htmx, sqlx 0.9 (SQLite and Postgres), `time`,
`async-trait`.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md` (§4 Decider, §5
Executor, §8 Shadow, calls 4, 6, 10). Conventions from the DE 3/8 plan.

**Branch:** `feat/axl-395618c7-rules`, stacked on `feat/axl-8b88265d-decide-act` (DE 3/8).

## Calls (mine, for the owner to check)

1. **Open rules, string ids.** `RuleId` becomes a newtype over `&'static str` with the
   built-in ids as associated constants (`RuleId::CI_NOTE`, …); the stored and shown rule is
   the string. Labels come from the registry; an id the registry does not know shows as is.
2. **Common skip is only "no task linked".** "PR is not open" moves into each rule (the stage
   and stack rules act on merged PRs). Rules share `open_skip(s)` for that.
3. **`Decision::Satisfied`.** A rule whose own condition holds but whose effect GitHub or Axle
   already shows (the child already targets the base, the task is already done or at the
   stage) returns `Satisfied { rule, reason }`. The executor records it as a skip with
   `detail.satisfied = true`; the comparator counts it as a match for an old action. A rule
   never returns `Satisfied` when its own condition fails: then it skips with that reason,
   so an old action the engine would not have taken shows as **old only**.
4. **Custom actions in shadow.** `ActionKind::Custom { kind, payload }` with a registered
   handler is recorded `pending` like a built-in action (shadow sends nothing and never calls
   `execute`); without a handler it is recorded `skipped` with reason
   `no handler for action kind \`<kind>\``. Handler kinds may not reuse a built-in word.
5. **Rules without a legacy counterpart** (custom rules) get no comparison for skips; their
   actions are written as **engine only** with the old reason `no legacy rule`, at once
   (there is nothing to wait for).
6. **Recently settled tasks.** New store read `delivery_settled(since)`: tasks `done` or at
   their project's last stage, updated at or after `since`, shaped like `delivery_in_flight`.
   The rule pass and the observer's one-by-one reads cover them for `2 × SHADOW_WINDOW`.
7. **Release facts live on the merged PR's snapshot** (`PrSnapshot::delivery`, serde
   default), not in a new table: no migration, scoped tables stay **56**. The observer
   refreshes them on each repo item for linked merged PRs whose project has Released or
   Deployed: one release (or tag) list, one deployment list, up to 5 deployment status reads
   and up to `MAX_COMPARES = 10` compares per item, reusing a stored compare result for the
   same release or deployment id.
8. **Containment is the release criterion.** A release or tag counts when it is eligible
   (not a draft or prerelease, tag matches `tag_pattern`) and the compare says it contains
   the merge commit; the oldest such release wins. The old poller's "published after the
   oldest merge" window is not needed (containment implies it) and is not ported.
9. **Task-level rules act from one PR.** `auto_complete` acts from the task's top open PR
   (the last open one in stack order) for a clean stack, and from the PR whose merge landed
   last for a merged stack; the task's other PRs skip with "the task completes from PR #N".
10. **Not ported in this step:** the restack note on a rewritten parent and the conflict
    note's restack suppression; any difference they cause shows on the Shadow tab.

## Global Constraints

- Store recipe (AGENTS.md): trait method in `src/store/mod.rs`; shared types in
  `src/store/github.rs`; bodies in `src/store/{sqlite,postgres}/github.rs`; delegates in both
  `mod.rs`, `src/store/metered.rs`, `tests/common/pausing_store.rs`; a `store_matrix!` test
  and a `pg_scope_matrix!` isolation test.
- No migration; scoped tables stay 56.
- The shadow engine sends no forge write and writes no task, message, note, mark or stage.
- Time from `Clock`; rules take `now`.
- Stored words: rules `ci_note`, `findings_note`, `review_round`, `stack_retarget`,
  `conflict_note`, `auto_complete`, `stage_merged`, `release_stage`, `deploy_stage`. Action
  kinds: `retarget_pr`, `note_retarget_command`, `note_conflict`, `complete_clean`,
  `complete_merged`, `reopen_task`, `advance_merged`, `advance_released`,
  `advance_deployed`, plus custom kinds.
- UI: DESIGN.md, PRODUCT.md; the rule filter lists the registry's rules by label.

## Review Focus

1. **A rule that silently returns nothing.** `decide` returns one decision per registered rule
   for an open, merged, closed, draft and unlinked PR. Test: `decide_returns_one_decision_per_rule`
   over the builtin registry (9 rules) and one custom rule.
2. **A satisfied skip that hides a difference.** The old poller auto-completed a task whose
   stack the engine finds not clean: plain skip, **old only**. Test:
   `auto_complete_done_task_not_clean_is_plain_skip` and `pass_old_only_auto_complete`.
3. **Stack parents across tasks.** A child in another task whose base is a merged parent's
   branch is retargeted to the parent's base, following a chain of merged parents. Test:
   `retarget_follows_merged_chain`.
4. **A task that leaves in-flight before the engine looks.** Test:
   `pass_compares_recently_settled_task` (task done by the old poller; engine decides on the
   merged snapshot within the window and matches).
5. **Duplicate rule ids and handler kinds.** Test: `registry_rejects_duplicate_id`,
   `handlers_reject_builtin_kind`.

---

### Task 1: The open rule seam

**Files:** Modify `src/delivery/engine/decide/mod.rs`, `decide/{ci_note,findings_note,review_round}.rs`,
`src/delivery/engine/execute.rs`, `src/delivery/engine/compare.rs`, `src/delivery/engine/rules.rs`,
`src/delivery/engine/shadow.rs`, `src/http/mod.rs`, `src/ui/engine.rs`, `src/ui/task_page.rs`,
`templates/_engine_activity.html`. Create `src/delivery/engine/registry.rs`. Test: unit tests,
`tests/engine_extend.rs`.

**Interfaces (Produces):**
- `pub struct RuleId(pub &'static str)` with consts `CI_NOTE`, `FINDINGS_NOTE`, `REVIEW_ROUND`,
  `STACK_RETARGET`, `CONFLICT_NOTE`, `AUTO_COMPLETE`, `STAGE_MERGED`, `RELEASE_STAGE`,
  `DEPLOY_STAGE` and `as_str()`.
- `pub trait Rule: Send + Sync { fn id(&self) -> &'static str; fn label(&self) -> &'static str;
  fn decide(&self, s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext, now: OffsetDateTime) -> Decision; }`
- `pub struct RuleRegistry` — `new()`, `builtin()`, `register(Arc<dyn Rule>) -> Result<(), RegistryError>`,
  `rules() -> &[Arc<dyn Rule>]`, `get(id)`, `label(id) -> Option<&'static str>`, `len()`.
  `RegistryError::DuplicateRule(String)` / `DuplicateHandler(String)` / `BuiltinKind(String)`.
- `ActionKind::Custom { kind: String, payload: serde_json::Value }`; `word(&self) -> &str`.
- `#[async_trait] pub trait ActionHandler: Send + Sync { fn kind(&self) -> &str;
  async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome; }`,
  `pub enum HandlerOutcome { Done, Failed { class: String, message: String }, Skipped { reason: String } }`,
  `pub struct ActionTarget<'a> { key: &'a PrKey, head_sha: &'a str, task_id: Option<Uuid> }`.
- `pub struct ActionHandlers` — `new()`, `register(Arc<dyn ActionHandler>) -> Result<(), RegistryError>`, `get(kind)`.
- `Decision::{Act(Action), Skip { rule, reason }, Satisfied { rule, reason }}`, `rule: RuleId`.
- `RuleContext` gains `extensions: &'a Extensions` (`HashMap<String, serde_json::Value>`, empty by default).
- `decide(registry: &RuleRegistry, s, marks, ctx, now) -> Vec<Decision>`.
- `Executor::shadow(store).with_handlers(Arc<ActionHandlers>)`.
- `RulePass::new(..)` unchanged; `.with_rules(Arc<RuleRegistry>)`, `.with_handlers(Arc<ActionHandlers>)`.
- `AppState { engine_rules: Arc<RuleRegistry>, action_handlers: Arc<ActionHandlers> }`,
  `with_engine_rules(RuleRegistry)`, `with_action_handlers(ActionHandlers)`; defaults builtin / empty.

- [ ] **Step 1:** Tests: `registry_rejects_duplicate_id`, `builtin_registry_order`,
  `handlers_reject_builtin_kind`, `custom_action_without_handler_is_skipped` (executor),
  and `tests/engine_extend.rs::custom_rule_and_handler_through_public_api` (a `Rule` that acts
  with `ActionKind::Custom { kind: "acme.ping" }` on every open PR, registered through
  `AppState::with_engine_rules`; one rule pass; `engine_actions` has an `acme.ping` row
  `pending`; the Activity tab lists it under the rule's label; a second registry with the same
  id is rejected; without the handler the row is `skipped` "no handler for action kind `acme.ping`").
- [ ] **Step 2:** They fail to compile.
- [ ] **Step 3:** Implement; move the three rules to `Rule` impls (`CiNote`, `FindingsNote`,
  `ReviewRound`); comparator `old_side` returns `None` for an id with no legacy counterpart (call 5).
- [ ] **Step 4:** `cargo test --lib engine` and `--test engine_decide --test engine_extend --test engine_shadow --test ui` pass.
- [ ] **Step 5:** Commit `feat: open the engine's rule set to embedders`.

### Task 1b: Observer extensions (owner's addition)

**Files:** Create `src/delivery/engine/extend.rs`; modify `model.rs` (`PrSnapshot::extra`,
`extra_errors`, both `#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]`;
`PrSnapshot::extra::<T>(key) -> Option<T>`), `observe.rs` (`Observer::with_extensions`,
`with_extension_timeout`; run after the forge read, before the upsert), `shadow.rs`,
`src/http/mod.rs` (`AppState::with_observer_extensions(ObserverExtensions)`, default empty).
`pr_snapshots.snapshot` is JSON, so no migration.

- `#[async_trait] pub trait ObserverExtension: Send + Sync { fn key(&self) -> &'static str;
  async fn extend(&self, repo: &RepoRef, snapshot: &PrSnapshot) -> Result<serde_json::Value, ExtensionError>; }`
- `ExtensionError { class, message }`; `EXTENSION_TIMEOUT = 5 s`, `EXTENSION_CONCURRENCY = 4`.
  An error or timeout leaves the key absent and writes `extra_errors[key] = class`
  (`timeout` for a timeout); the observe never fails on it.
- Tests (`tests/engine_extend.rs`, public API): `extension_fact_reaches_a_pure_rule`
  (`{"plan":"pro"}` → a custom rule acts), `failing_extensions_leave_keys_absent_and_observe_succeeds`,
  `old_snapshot_without_extra_decodes`.
- Commit `feat: let embedders attach facts to engine snapshots`.

### Task 2: Context for the remaining rules, and recently settled tasks

**Files:** `src/delivery/engine/decide/mod.rs`, `src/delivery/engine/rules.rs`,
`src/delivery/engine/observe.rs`, store files per recipe. Test: `tests/store_delivery_settled.rs`
(store_matrix), `tests/store_isolation/github.rs`.

**Interfaces (Produces):**
- `Store::delivery_settled(since: OffsetDateTime) -> StoreResult<Vec<InFlight>>` (call 6).
- `TaskLink { task_id, status, stage: Option<DeliveryStage>, completed_at: Option<OffsetDateTime> }`
  (`stage`: greatest `task_stages` row or `delivery_stage`; `completed_at`: newest Done event
  that completed into delivering).
- `RuleContext` gains `auto_complete: bool`, `retarget_stacked: bool`,
  `stack: &'a [StackMember]` (`StackMember { number: i64, snapshot: Option<PrSnapshot> }`, the
  task's PRs in stack order, this one included), `parents: &'a [PrSnapshot]` (stored snapshots of
  same-repo PRs whose source branch is this PR's target, then theirs, up to 5 deep; nearest first),
  `delivery: &'a DeliveryContext` (`stages`, `release_source`, `tag_pattern`, `deploy_source`,
  `required_environment`).
- `open_skip(s) -> Option<String>`.

- [ ] Steps: failing store tests `delivery_settled_lists_done_and_last_stage_since` (done task
  updated after `since` listed; before not; cancelled not; in-flight not), isolation; implement;
  RulePass builds the context; observer adds settled PRs to its one-by-one reads; commit
  `feat: give engine rules the task's stack, stage and delivery settings`.

### Task 3: `conflict_note`

Acts when the PR is open, the task is `claimed` or `delivering`, and `merge_state == conflict`:
`NoteConflict { base, parent: Option<i64> }`, key `conflict_note:<pr>@<head>`. Skips:
mergeability unknown, not conflicting (`merge state is clean`), task status. Old side: a
`pr_conflict` event with `conflicting: true`, this number and head.
Tests: `conflict_acts_on_conflict`, `conflict_unknown_skips`, `conflict_names_open_parent`,
compare `conflict_event_matches`. Commit `feat: decide conflict notes in shadow`.

### Task 4: `stack_retarget`

Open child; nearest parent from `ctx.parents` whose `source_branch == target_branch`. Parent
open → skip; closed unmerged → skip; merged → base = first non-merged ancestor's source branch
along `ctx.parents`, else the last merged one's target. Child already targets base →
`Satisfied`. `retarget_stacked` and `can_write` → `RetargetPr { child, parent, base }`, else
`NoteRetargetCommand { … }`; key `stack_retarget:<pr>@<parent>-><base>`. Old side: the note
subject `Stacked PR #N retargeted after parent PR #P merged` (any time), kind by body prefix
`Parent PR merged; PR #N now targets` (retarget_pr) or command (note_retarget_command).
Tests: `retarget_acts_after_parent_merge`, `retarget_without_write_is_command_note`,
`retarget_follows_merged_chain`, `retarget_already_on_base_is_satisfied`, compare
`retarget_note_matches`. Commit `feat: decide stack retargets in shadow`.

### Task 5: `auto_complete`

Setting off → skip. Clean stack (`claimed`, every open stack PR clean: open, not draft, not
conflicting, CI passing, reviewed on head by a non-author approve/comment review or a clean
round, no change request, every thread read and resolved, no pending request, no cap note) →
`CompleteClean` from the top open PR. Merged stack (`claimed`/`blocked`, no open PR, this PR
merged into the default branch, landed last) → `CompleteMerged`. `delivering`, stage before
Merged, `completed_at` set, unresolved non-outdated threads opened after it → `ReopenTask`.
Done/delivering task whose condition holds → `Satisfied`. Old side: `done` event with
`payload.auto` `clean_pr` (head) / `merged`; `reopened` event with this number and head.
Tests: `auto_complete_clean_from_top_pr`, `auto_complete_other_pr_skips`,
`auto_complete_not_clean_names_why`, `auto_complete_merged_stack`, `reopen_on_new_threads`,
`auto_complete_done_task_not_clean_is_plain_skip`, `auto_complete_off_skips`, compare
`auto_complete_events_match`. Commit `feat: decide auto-complete and reopen in shadow`.

### Task 6: `stage_merged`

Merged PR; project stages include Merged; no open PR in the stack; merged into the default
branch, or into a merged parent's branch whose chain reached the default branch → `AdvanceMerged { sha }`
(key `stage_merged:<task>@<sha>`); stage ≥ Merged → `Satisfied`. Skips: open, closed unmerged,
merged elsewhere, follows open parent, other PR open. Old side: a `merged` task-stage row.
Tests: `merged_into_default_advances`, `merged_through_parent_chain_advances`,
`merged_elsewhere_skips`, `already_merged_is_satisfied`, compare `merged_stage_matches`.
Commit `feat: decide the Merged stage in shadow`.

### Task 7: Release and deployment facts

**Files:** `src/delivery/engine/model.rs` (`DeliveryView`, `ReleaseSeen`, `DeploymentSeen`,
`DeployState`), `forge.rs` (`releases`, `deployments`, `contains`, defaults `Ok(None)`),
`github/mod.rs` + `github/releases.rs`, `observe.rs` (`refresh_delivery`).
GitHub: `/releases?per_page=20`, `/tags?per_page=50`, `/deployments?per_page=30`,
`/deployments/{id}/statuses?per_page=1`, `/compare/{base}...{head}` (`ahead`/`identical` →
true, others false, 404 → false).
Tests: `engine_github::releases_tags_deployments_and_compare` (stub),
`engine_observe::refresh_delivery_records_contained_release` (fake forge),
`old_snapshot_without_delivery_decodes`. Commit `feat: observe releases and deployments for merged PRs`.

### Task 8: `release_stage` and `deploy_stage`

Merged PR with a merge commit; project stages include the stage; source is GitHub
(releases/tags; deployments). Oldest eligible contained release → `AdvanceReleased { version, id }`;
contained successful deployment to the required environment (any when blank, ASCII case
ignored) → `AdvanceDeployed { environment, id }`. Stage reached → `Satisfied` if a contained
one is seen, else skip. Skips: not merged, source not GitHub, not read yet, none contains,
N not compared. Old side: `released` / `deployed` task-stage rows.
Tests: one per branch, compare `release_stage_matches`. Commit `feat: decide Released and Deployed in shadow`.

### Task 9: Pass-level tests, docs, UI

`tests/engine_decide.rs`: `pass_compares_recently_settled_task`, `pass_old_only_auto_complete`,
`pass_records_all_rules` (9 decisions). Docs: `docs/delivery.md` (shadow decisions table, all
rules), `docs/architecture.md` ("Extending the engine"), `docs/web-ui.md` (rule filter),
spec note. Commit `docs: engine rules, extension seam`.

### Task 10: Verify and review

fmt, clippy (`--all-targets --features pg-tests -- -D warnings`), full SQLite `cargo test`, pg
variants of touched binaries, `codex review --base feat/axl-8b88265d-decide-act` (≤ 2 rounds).
