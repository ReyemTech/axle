# Wake engine design

## Goal

Route every wake source through one deterministic policy engine while retaining the existing wake delivery and logging contracts. A policy decision must explain why it sends, waits, or drops an intent. Autonomy may defer work but must not leave claimable work stranded.

## Model

A wake intent identifies origin/trigger, target project/session/task, channel, creation time and expiry. A snapshot supplies autonomy and pause settings, quiet hours, current session state/capacity, subscription eligibility/usage, claimable tasks, and channel activity. `decide(intent, snapshot)` is pure and returns `Send`, `Hold { until, reason }`, or `Drop { reason }`.

All producers (human start/wake, task/message hooks, delivery notices, deferred retries, and autonomy) submit intents. One perform step follows a send decision, with at most one perform per channel per tick and coalescing compatible task intents. Held intents are reconsidered on every tick until sent or expired; refusal does not consume the intent. Human Start/Wake bypass session caps. Explicit autonomy off, paused wakeups, and quiet hours remain respected.

## Eligibility and ordering

Subscribed idle sessions can receive claimable tasks while their subscription usage limit permits it. Creator sessions remain eligible but rank last. Preserve current task pick order. Session caps, rate heuristics, and autonomy budgets can delay work; they cannot permanently exclude the only eligible recipient.

## Compatibility and observability

Keep `WakeTrigger`, hook/channel contracts, and wake attempt log/retention semantics. Persist useful decision reasons and expose them through explain output and UI. No shadow mode: switch all producers directly to the common engine.

## Validation

Add pure decision tests covering the gate × origin combinations and integration regressions for each reported incident, including retry-until-expiry, cap bypass, creator fallback, subscription usage, quiet hours, explicit autonomy off, pause, coalescing, and at-most-one perform per channel. Store behavior remains backend-paired with `store_matrix!` tests.

Update concepts, configuration, and CLI documentation in the same change.
