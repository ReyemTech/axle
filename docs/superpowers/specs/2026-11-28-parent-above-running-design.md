# A new parent above a running task

Status: approved by the owner, 2026-11-28 (option A: only when the task has work of its own).
Axle task 01a220cf-8e74-72fb-9281-441faa481440. Plan:
`docs/superpowers/plans/2026-11-28-parent-above-running.md`.

## Problem

An agent working a claimed task X adds a subtask to it. X becomes a parent whose only child
is the new subtask, so when that subtask finishes, "all children done → parent moves to
review" fires on X although X's own work is not finished.

## Design

`task_create(parent = X)` puts a new parent above X when X is running and already has work
of its own. All of these hold:

- X is `claimed` or `blocked` and held by a session. A `planning` X refuses subtasks through
  the plan gate, as before.
- X has no subtasks and never had a parent put above it.
- X has own work: a post (kind `message`) in X's thread by X's owning agent after that agent
  first claimed X, or a pull request linked to X (delivery's `task_prs` row, as
  `task_update { pr }` or a branch match writes it). Folded agents
  resolve through `merged_into`. Since resume-after-compaction landed, a workspace set with
  `task_update` while X's current owner session held it (an explicit `task_workspaces` row
  pinned to that session) counts too; automatic capture does not, as every claim records
  one.

Splitting a task right after claiming it, with no own work yet, gives a normal subtask: the
coordinator flow "claim a parent, then add its subtasks" is unchanged.

When it applies:

- A new parent P is created with X's title, body and projects: X's home project and X's
  participating projects (moved from X to P, since a subtask belongs to one project). The
  subtask's project follows the normal rule (X's or one X spans; with G, X's own). P takes
  X's place, under X's old parent G, if any.
- P is `claimed` by X's owner and session, with a fresh lease (renewed by the same
  heartbeats) and a `claimed` event. So the normal rule moves P to `review` once both its
  subtasks are done. P is not plan-gated, keeps X's `sanctioned` flag and request chain, and
  its creator is X's creator, so P's thread notes reach whoever asked for the work.
- X moves under P and keeps everything else: id, owner, session, lease, epoch, status,
  thread, history and links. Only `parent_id`, `version` and `updated_at` change.
- The subtask goes under P. The covering rule (a child the holder of a sanctioned task
  creates is routed) applies as it would under X. Later `task_create(parent = X)` calls go
  under P too (X has a `moved_under_new_parent` event), so P is inserted at most once.
- History: P gets a `created` event (payload: `above`, `subtask`, `previous_parent`), a
  `claimed` event and a system note in its thread naming both subtasks; X gets
  `moved_under_new_parent` (payload: `parent`, `previous_parent`, `subtask`). Nothing is
  rewritten.
- Responses: `task_create` returns the subtask with `added_under` (P's id) and `placement`
  (a sentence with ids only, so no peer text needs framing). There is no `/v1` task
  creation; the web UI's create goes through the same service.

## Store

The placement is decided by the store, under its lock, in both backends:

- `insert_task` re-reads the parent with the insert. If the parent is `claimed` or `blocked`
  and either matches the rule or already had a parent put above it, it writes nothing and
  returns `ParentRunning`. This closes the race where the service read X as open (or without
  own work) and X was claimed and worked on before the insert.
- `Store::insert_parent_above` is one transaction. Postgres takes `MERGE_LOCK` shared, then
  `TASK_LOCK`, then X's row; SQLite runs under its write lock. Its guard is the same rule
  plus "X's parent is still the one read". X's owner, session, `sanctioned` flag and chain
  are read there and copied to P. Project and creator ids resolve through `merged_into`
  inside the transaction. All times come from the service's clock.
- The service loops at most three times: a `ParentRunning` re-reads X and tries the
  insertion; a guard miss decides again. No migration: the marker is X's
  `moved_under_new_parent` event.
