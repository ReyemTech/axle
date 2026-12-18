# Plan: Auto-restack (Rebases 4/5)

Design: `docs/superpowers/specs/2026-12-18-auto-restack-design.md`.

1. Add the `delivery.auto_restack` setting (`off` / `shadow` / `on`, default `shadow`) to
   `src/settings.rs`, with its reader, the settings UI labels, and the key counts in tests.
2. Add `src/delivery/engine/auto_restack.rs` with the `Restacker` seam (`plan`, `build`,
   `push`), `RestackAsk` (with its deadline), and the pure planner (overlay from the two
   trees, path and directory overlap, caps). Add unit tests.
3. Add `src/delivery/github/rebuild.rs`, a child module of `client.rs`: the compare, commit
   and tree reads, the Git Data rebuild, and the `updateRefs` push leased on `beforeOid`,
   all with the write credential.
4. Hook `Projector::restack`. For a direct child with no carried branches:
   - Recover an earlier push from the engine log.
   - Otherwise run the auto-restack: guards (same repository, no unseen push), plan, then
     in `on` build, log intent, push, log `done` and post the note. An unanswered push
     leaves the restack unclaimed and is retried (at most 3 times). Anything else gets the
     note.
5. Add `DeliveryService::note_auto_restacked` (the note and the restack marker, once). Wire
   `with_restacker(writer)` in the runner.
6. Add tests:
   - Engine decision tests: clean push, conflict, check failure, unseen push, fork child,
     unknown-repository child, shadow, recovery from a `done` or intent row, and an
     unanswered push.
   - Stub integration tests: request bodies and lease, overlap with no writes, refused
     lease, passed deadline.
7. Update the docs (`delivery.md` Auto-restack, `configuration.md`, `web-ui.md`). Run the
   targeted tests and `just lint`, then do the local Codex review rounds.
