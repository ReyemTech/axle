# Board fragment render cache plan

Date: 2026-12-14
Status: implemented

1. Add a shared EventBus generation that advances after a published or relayed event is
   durable and before subscribers are woken.
2. Add a 128-entry Board fragment cache to `UiState`, keyed by generation, a 30-second time
   bucket, resolved project, priority, canonical expanded columns, density, and explicit All
   projects scope. Coalesce same-key misses with a bounded active-flight map and serialize
   overflow misses through one shared gate with a cache recheck. Block new keyed registrations
   while overflow callers are queued or rendering.
3. Route `/ui/board/columns` through the cache, render with a fixed CSRF placeholder, and
   substitute the current session's token for each response.
4. Cover miss coalescing, overflow miss coalescing during slot release, key separation,
   generation/time-bucket pruning, storage cap, event refresh, time-dependent lease refresh,
   density and expansion differences, and per-session CSRF substitution.
5. Run formatting and the relevant Rust test suites, then review the diff against the stack
   base before pushing.
