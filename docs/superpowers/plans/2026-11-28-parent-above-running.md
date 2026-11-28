# Plan: a new parent above a running task

Spec: `docs/superpowers/specs/2026-11-28-parent-above-running-design.md`. Axle task
01a220cf-8e74-72fb-9281-441faa481440.

1. Domain: event kind `moved_under_new_parent`.
2. Store, both backends, one rule (`parent_above_rule!`): the running task is `claimed` or
   `blocked`, held, has no subtasks, was never moved under a new parent, and has own work (a
   `message` post by its owning agent after that agent first claimed it, folded agents
   resolved; or a linked pull request, a `task_prs` row).
   - `insert_task` re-decides the placement under its lock and returns
     `TaskInsert::ParentRunning` (nothing written) when the parent is running and either
     matches the rule or already had a parent put above it.
   - `insert_parent_above`: Postgres takes `MERGE_LOCK` shared, `TASK_LOCK`, then the task's
     row; SQLite runs under its write lock. The guard is the rule plus "parent unchanged".
     It writes the new parent claimed by the task's owner and session with a lease (time
     from Rust), the task's sanctioned flag and chain (`parent_above_rows`, shared by both
     backends), moves the task's extra projects up, moves the task, writes the subtask
     (covering rule re-checked) and the four events and three messages.
3. Service: `create_placed` / `create_from_message_placed` return `Created` with a
   `Placement`. `insert` loops (at most `MAX_GUARD_RETRIES`): plan gate and project rule,
   redirect to an existing new parent, `insert_task`; on `ParentRunning` re-read the task and
   call `insert_above`; a guard miss decides again; too many misses is `ParentChanged`.
   Routing (`ChildOfSanctioned`, `StartNow`) applies to the subtask either way.
4. MCP: `task_create` adds `added_under` and `placement`; tool description.
5. Tests (`store_matrix!`): the store re-check (failing first: open-then-claimed parent,
   blocked parent, already moved parent, posts that do not count), the PR signal, claimed
   and blocked insertion with the new parent held by the owner, a task just claimed gets a
   normal subtask, open task, task with subtasks, owner and lease kept, place under the old
   parent, finishing the subtask does not review the task, the new parent reviews once both
   are done, later subtasks, projects moving up. The plan gate test keeps refusing subtasks
   of a `planning` task. MCP placement test, UI board and page test.
6. Docs: `concepts.md`, `mcp-tools.md`, `web-ui.md`.
7. `cargo fmt --check`, clippy with `pg-tests`, `cargo test`, Postgres run.
