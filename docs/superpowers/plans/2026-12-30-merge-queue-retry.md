# Merge queue retry implementation plan

The [design](../specs/2026-12-30-merge-queue-retry-design.md) extends the
Rust delivery engine and its SQLx send ledger. Preserve the current cooldown,
lease ownership, merge safeguards, history and single Ready to merge card.

1. Commit the five failing acceptance specs before product changes.
2. Reproduce the two historical skipped sends in tests/store_engine_sends.rs.
   Race claims and check near misses. Add one shared exact-match predicate in
   src/store/engine.rs and reclaim under the SQLite and PostgreSQL claim
   transactions. Verify fresh decisions and head checks in the live engine.
3. Exercise default, one and overridden admission limits in the live engine.
   Add delivery.merge_queue_attempts to src/settings.rs and pass the effective
   value from engine/rules.rs to execute.rs. Preserve queue-only counting.
4. Test explicit hard refusals and hostile detail through the client, engine
   and Needs you. Classify and sanitize enqueue detail in delivery/github,
   propagate it through service/delivery, and verify the existing card clears.
5. Update delivery and UI documentation. Run the five filters in the task
   spec, adjacent tests, cargo fmt --check and clippy with pg-tests. Review
   unknown messages, absent detail, stale heads, mixed errors and lease races.
