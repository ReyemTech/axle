# Plan: autonomy nudge gaps

1. Add validated autonomy settings and paired migration/store state for turn-report idempotency and reminder cooldown.
2. Extend accepted turn reporting to identify real Busy → Idle completions, compare task activity during the turn, and enqueue one reminder per session/turn subject to ownership/progress rechecks and cooldown.
3. Extend the autonomy world/snapshot and Needs you rendering with busy-silence informational hints, clearing/suppressing them under the approved conditions.
4. Add store-matrix, service, and UI coverage for turn acceptance, progress, dedupe, cooldown, thresholds, clearing, active delegations, and non-escalation.
5. Update configuration and UI/MCP docs, then run formatting, focused tests and Clippy.
