# Blocked-by dependencies, PR 1: plan

Spec: `docs/superpowers/specs/2026-12-07-blocked-by-design.md`. Task `axl-fdc2398a`.

1. **Domain and migration.** `LinkKind::BlockedBy` (`blocked-by`) and the input alias
   `LinkKind::Blocks` (never stored); labels. Migration `202612071906_blocked_by_links.sql`
   in `migrations/sqlite/` (rebuild `task_links`) and `migrations/postgres/` (swap the CHECK).
2. **Links.** `relate_tasks` (both backends) writes `blocks` reversed, locks the blocked row
   on Postgres, refuses cycles (`Related::Cycle`). `related_payload` reports each link as
   seen from the edited task. Service: `TaskError::BlockCycle`, normalisation.
3. **Gate.** A `blockers_clear!` SQL fragment per backend, used by `claimable!` (claim next,
   claimable), the claim `UPDATE`'s pickup branches and `autonomy_open_tasks`. `ClaimAttempt`
   gains `blocked_by`, read under the lock when the claim missed; `TaskService::claim` returns
   `TaskError::Blocked`. New store method `unsatisfied_blockers(task)`.
4. **Unblock.** `unblock_done` (both backends) handles waiting tasks for done and merged
   targets and releases dependents of satisfied tasks (`release_dependents`); `Unblocked`
   gains `dependencies`. Called from `transition_in` (done, cancelled, moved ancestors) and
   `advance_locked`. Postgres `transition_in` takes `TASK_LOCK` for cancels. The services
   publish through one `Notifier::unblocked`, which announces released tasks as new work.
5. **Create.** `NewTask::blocked_by`; `insert_task` and `InsertParentRequest` carry the
   blocker ids and write the links in the insert transaction; no announce while gated.
6. **MCP.** `task_create.blocked_by`, `related` kinds `blocked-by` / `blocks`, `task_get`
   `blocked_by` / `blocks`, the claim error.
7. **Tests.** `tests/store_blocked_by.rs` (`store_matrix!`): gate on claim, claim next,
   claimable, available, pickup; satisfied on merged, done, cancelled; alias; self and cycle;
   unrelate; race; notice and wake once; `waiting_on` merged. MCP tests in
   `tests/mcp_tools.rs`.
8. **Docs.** `docs/mcp-tools.md`, `docs/concepts.md`.
