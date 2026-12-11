# Blocked-by task dependencies (PR 1 of 2)

Task `axl-fdc2398a`, parent `axl-ab7e60b7`, approved option C. This PR is the server side:
links, the claim gate, the unblock notice and the `waiting_on` change. PR 2 (the board and
task page) builds on it.

## Problem

A task that cannot start before another one lands (a migration before the code that reads
it, an API before its client) has no way to say so. Agents pick it up, find out the
prerequisite is missing, and block it by hand with `waiting_on`. Nothing stops the next
agent from claiming it either.

## Decisions

**Storage: one directional row in `task_links`.** A new kind `blocked-by` joins `relates`,
`follow-up` and `duplicate`. The row is written from the blocked task to its blocker
(`task_id` blocked, `target_id` blocker), like `follow-up of`. The input alias `blocks` (this
task blocks the other one) is normalised to the same row, written from the other task. The
stored `kind` is never `blocks`: the CHECK constraint only gains `blocked-by`. Labels follow
`LinkKind::label`: `blocked by` seen from the blocked task, `blocks` seen from the blocker.
The existing rule "one link per pair" stays, so a pair that was `relates` becomes
`blocked-by` when re-linked.

The migration (`202612071906_blocked_by_links`) widens the CHECK. Postgres drops and re-adds
the named constraint; SQLite rebuilds `task_links` (it has no inbound references) and
recreates its indexes and scope triggers.

**Satisfied.** A blocker is satisfied when its status is `done` or `cancelled`, or its own
delivery stage (its `task_stages` rows, the same "own stage" the parent rule and `unlink_pr`
read) is `merged` or later. Code that lands is enough to build on; a release is not waited
for. One SQL fragment states this rule in each backend and every reader uses it.

**Refusals.** A self-link is refused (`a task cannot be linked to itself`). A cycle is refused
under the link write's lock: before writing `B blocked-by A`, the store walks what A depends
on (recursive CTE, at most 64 levels) over both kinds of edge, `blocked-by` links and the
`waiting_on` task of blocked tasks, and refuses when it reaches B: `blocked-by axl-… would
make a cycle: …`. A wait is refused the same way when the target depends on the waiting task
through either kind of edge (`waiting on task … would make a cycle`), in the service check
and in the store's `wait_allowed` under the wait lock.

**The claim gate lives in the guarded SQL.** `claim_task`, `claim_next_task`,
`claimable_tasks` and `autonomy_open_tasks` all add `NOT EXISTS` over unsatisfied blockers.
In the claim it is part of the `UPDATE`'s `WHERE` for the pickup branches (open work and an
expired lease); the same agent taking back its own held task is not gated, since that is a
resume, not a pickup. A gated direct claim returns `TaskError::Blocked { by }` with
`blocked by axl-xxxxxxxx` (comma-separated when several; ids only, since a title is
peer-written and the error reaches agents unframed), read under the claim's
lock. `fetch_inbox`'s `available_tasks` reads `claimable_tasks`, so it follows.

Race: on Postgres a claim locks the task row `FOR UPDATE`, and a link write locks the blocked
task's row too (it already holds `TASK_LOCK`; for the `blocks` alias it now also locks the
other task's row), so either the claim commits first and the link is added to a claimed task,
or the link commits first and the claim's guard sees it. SQLite has a single writer.

**Unblock notice.** When a blocker becomes satisfied, each task it blocks that is `open` and
has no unsatisfied blocker left gets, in the same transaction, an `unblocked` event (payload
`blocked_by`, `reached`) and a system note in its thread (to the task's thread, so its creator
reads it, as the `waiting_on` notice does): `unblocked: blocker axl-xxxxxxxx (<id>) is merged;
nothing blocks this task any more, so it is open to claim.` (the blocker by id only). After the commit the service fires the
new-task wake (`WakeService::announce_new_task`, which honours `work.wake_on_new_task`).

The hook is the store's `unblock_done`, which every write that finishes a task already calls,
now also called for a task that was cancelled and for the task whose stage moved
(`advance_stage`). It fires once per gating of the dependent: the release event records the links it covers
(`gating`, read under the write lock), and a dependent whose earlier release covers every
link it has now is skipped, so a blocker that is merged and then done, or another
blocker finishing after the release, does not announce again; a blocker added later gates it
again and its satisfaction releases it again. On Postgres every satisfying write holds `TASK_LOCK` (transitions to
`cancelled` now take it as transitions to `done` do), so two blockers finishing at once are
serialised and exactly one of them sees the dependent free. Removing the last blocker with
`unrelate` posts nothing: the editor knows.

A new task with unsatisfied blockers is not announced at creation, and a pending new-task
wake for a task that is gated again is dropped when it would fire.

**Option C: `waiting_on {task}` follows merged too.** A blocked task waiting on a task is
unblocked when that task is done (as before) or when its own stage reaches `merged`. The note
says which (`is done` / `is merged`). A later `done` finds nothing waiting, so nothing fires
twice.

**`task_create { blocked_by }`.** Validated like `related` (ids exist, no duplicates, at most
`MAX_LINKS`). The links are written in the same transaction as the task, so the task is never
claimable without them, and the task is not announced while gated.

**`task_get`.** Adds `blocked_by` and `blocks`, each `[{id, short_id, title, satisfied}]`.
`satisfied` is the blocker's state: for `blocked_by` the other task's, for `blocks` this
task's. `related` keeps listing every link, with the new labels.

## Out of scope (PR 2)

Board badges, the task page's link form for the new kinds, and showing gated tasks apart in
the UI.

## Addendum (2026-12-11): dependencies name their stage

"Merged is enough" held inside one project but not across them: a dependent that needs another
project's published package was freed at the blocker's merge, before the release existed (iac
waiting on nimbus). [Dependency stages](2026-12-11-dependency-stages-design.md) replaces the
fixed rule: each `blocked-by` link and each `waiting_on {task}` wait stores an `until`
(`merged`, `released`, `deployed`, `done`; `NULL` reads as `merged`), the one SQL fragment
compares stage ranks against it, and a cross-project dependency on a project that publishes
releases defaults to `released`. Option C becomes the `until = merged` case. The release
version and URL are carried in the unblock note and event.
