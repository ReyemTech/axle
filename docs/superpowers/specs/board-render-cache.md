# Board fragment render cache

Date: 2026-12-14
Status: approved

## Goal

When several tabs request the same Board columns fragment before the next durable event, render
the data-backed fragment once per server and reuse its markup. Each response must still carry
the requesting UI session's own CSRF token.

## Design

- `EventBus` exposes a shared generation counter. Local publishes and relayed events advance it
  after the durable outbox write/read and immediately before broadcasting. This ensures a
  handler woken by a broadcast cannot reuse a fragment from the previous generation.
- `UiState` owns a bounded in-memory cache shared by all sessions and tabs served by that
  `AppState`. Keys include generation, a 30-second time bucket, resolved project, priority,
  canonical expanded columns, card density, and explicit All projects selection (which changes
  generated links). The time bucket refreshes lease countdowns and auto-ack windows on periodic
  Board polls even when no event is published.
- A cache miss renders `_columns.html` with a dedicated CSRF placeholder. The cached string
  contains no session token. The handler substitutes the current session token after reading a
  hit or completing a render.
- Per-key async render gates coalesce identical concurrent misses while unrelated scopes can
  render concurrently. Entries from older generations and time buckets are pruned on insertion;
  the cache has a fixed 128-entry cap and at most 128 distinct active render flights.
- Store or template errors are returned and never cached.

## Verification

Cover concurrent same-key miss sharing, key differences, generation pruning, bounded storage,
event-driven refresh, shared markup with distinct per-session CSRF values, and density/expanded
column variations.
