# Dependency stages: a dependency waits for the stage it needs

Status: approved (owner, 2026-12-11). Live, no shadow mode. Built in four PRs; this document
covers all four, [the plan](../plans/2026-12-11-dependency-stages.md) tracks them.

## Why

iac task axl-fdf480ae was blocked by nimbus tasks whose **published npm package** it needed.
Axle unblocks a dependent when its blocker merges ([blocked-by](2026-12-07-blocked-by-design.md),
"merged is enough"), so iac was woken before the package existed and polled npm by hand. When
Nimbus v3.32.0 was actually released, nothing told it.

## The rule

A dependency names the stage it waits for, **`until`**: `merged`, `released`, `deployed` or
`done`. A `DependUntil` ranks `merged` 2, `released` 3, `deployed` 4, `done` 5, against
`DeliveryStage::rank` (`in_pr` 1 … `deployed` 4). The blocker satisfies it when:

- its status is `done`; or `cancelled` for a `blocked-by` link (a cancelled target still
  never frees a `waiting_on` wait, as before);
- else its own furthest stage (its `task_stages`) ranks at or above `until`. `done` ranks above
  every stage, so only the status meets it.

`DependUntil::satisfied` is the rule in Rust; `link_satisfied!` is the same rule in SQL, one
fragment per backend built on `stage_rank_sql!` / `until_rank_sql!` (the macros behind
`STAGE_RANK_SQL`). The claim gate (`blockers_clear!`), `UNSATISFIED_SQL`,
`unsatisfied_blockers_of`, `wait_allowed` and the `unblock_waiting` selection all use it, so
the gate and `unsatisfied_blockers` cannot disagree.

**Storage.** `tasks.waiting_until` and `task_links.until_stage`, `TEXT` with a CHECK on the four
values. `NULL` means `merged`: existing rows keep their behaviour and the migration writes no
row. New writes store the resolved value.

**Default, resolved at write time.** An explicit `until`, else `released` when the dependency
crosses projects (the dependent's project is not the blocker's) and the blocker's project has
the Released stage enabled and a release source other than `none`; else `merged`. Stored
resolved, so a later settings change does not move existing dependencies. The responses say
what was chosen (`task_create.blocked_until`, `task_update.until`, `task_get`).

A blocker project without a Released stage never reaches `released`: a link waiting for it is
freed when the blocker is done (at its last stage, through delivery).

## Freeing

`unblock_done` already runs on every finish and every stage move (`advance_locked`). It now
evaluates each dependent's `until` in SQL, so a release frees the `until = released`
dependents and a deploy the `deployed` ones. Dedupe is unchanged: a wait is freed once (its
status guard), a `blocked-by` dependent once per gating (the `unblocked` event's `gating`
array of `(target, created_at)`).

**Changing `until` re-arms.** Re-adding a link with another `until` rewrites the link (a new
`created_at`), so no earlier release covers it: the dependent is gated again and released
again once the blocker meets the new stage. Re-adding without `until` keeps the stored value.
The `related` event records `until` and `previous_until`; a block update records
`previous_until` beside the other `previous_*` values.

**What the note says.** The store reads the blocker's furthest stage, that stage's
`task_stages.detail` (`version`, `url` from the release signal) and the blocker's project key.
`Unblocked` and the event payload carry `stage`, `version` and `url`; the note reads
``unblocked: blocker axl-0d189b87 (github.com/acme/nimbus) is released as `v3.32.0`
(`https://…`); nothing blocks this task any more, so it is open to claim.`` The version and
URL are signal-written: capped at 64 and 300 characters, control characters and backticks
removed, a non-`http(s)` URL dropped, and quoted as code. The project key is Axle's own.

**Waits.** `WaitOnMerged` becomes `WaitAlreadySatisfied(target, until)`: a wait is refused only
when the target already meets the requested `until` (waiting on a merged task for its release
is allowed). `until` with anything but `waiting_on.task` is refused.

## Surfaces

- MCP: `waiting_on.until`; `related[].until` (only with `blocked-by` / `blocks`, else a clear
  error); `task_create.blocked_until` for all `blocked_by`; `task_get` entries gain `until`,
  `blocker_stage` and `label` ("waits for axl-0d189b87 to be released (now: merged)"), and
  `blocked.waiting_on` gains `until`.
- UI: the Dependencies rows say "Waits for axl-x to be released (merged now)"; the Link a task
  form has a stage select. Template edits stay local (a parallel PR reworks templates).

## The four PRs

1. **`until` (this design's core).** Domain, migration, both stores, services, MCP, UI, docs.
2. **The DependencyReady wake.** A dependent freed by a stage is woken with its own trigger;
   `NotRouted` reasons say why a freed task was not routed; the creator exclusion applies to
   cross-project dependencies only.
3. **Dependency notices.** A `dependency_notices` ledger, and FYI notes to related and
   follow-up tasks when a stage they care about is reached (not gating, informational).
4. **Release detail everywhere** (after #271). The release URL on the task page and in
   Engine Activity's listing of what a release freed.

## Not changed

Scope isolation (every query stays scope-bound; a cross-project pair in one scope works, none
crosses scopes), the cycle checks, `MAX_LINKS`, and the `blocks` alias.
