# Wake engine design

## Goal

Route every wake source through one deterministic policy engine while retaining the existing wake delivery and logging contracts. A policy decision must explain why it sends, waits, or drops an intent. Autonomy may defer work but must not leave claimable work stranded.

## Model

A wake intent identifies target (task, session, project fan-out, or broadcast), optional task, trigger, priority, origin, and expiry. A snapshot supplies autonomy and pause settings, quiet hours, current session state/capacity, active delegation state, subscription eligibility/usage, claimable tasks, and channel activity. `decide(intent, snapshot)` is pure and returns `Send`, `Hold { until, reason }`, or `Drop { reason }`. Before an autonomy session wake is performed, the dispatcher refreshes whether that session has an open delegation; `subagent working` holds are retried by the autonomy pass or pending-wake tick.

All producers (human start/wake, task/message hooks, delivery notices, deferred retries, and autonomy) submit intents. Project fan-out expands to eligible recipients, and taskless broadcast inbox intents coalesce into one session perform. One perform step follows a send decision, with at most one perform per channel per tick and coalescing compatible task intents. Held intents are reconsidered on every tick until sent or expired; refusal does not consume the intent. Human Start/Wake bypass session caps. Explicit autonomy off, paused wakeups, and quiet hours remain respected.

The exhaustive `WakeTrigger::ALL` list currently has 24 variants (the initial task estimate was 26). Autonomy resume and both handoff triggers retain their custom prompt text and idle threshold as intent metadata, then enter the same session submit dispatcher; the channel performer preserves their retry behavior. A project-level NewTask hold with no recipient is recorded against the task and stays in the queued-task retry path; that retry retains the NewTask trigger until a send succeeds, rather than converting it to Queue.

## Eligibility and ordering

Subscribed idle sessions can receive claimable tasks while their subscription usage limit permits it. Creator sessions remain eligible but rank last. Preserve current task pick order. Session caps, rate heuristics, and autonomy budgets can delay work; they cannot permanently exclude the only eligible recipient.

## Compatibility and observability

Keep `WakeTrigger`, hook/channel contracts, and wake attempt log/retention semantics. Persist useful stable decision reasons in the existing wake attempt detail and expose them with `axl wake explain`, task history UI, and Needs-you reasons. No shadow mode: switch all producers directly to the common engine.

## Validation

Add pure decision tests covering the gate × origin combinations and integration regressions for each reported incident, including retry-until-expiry, cap bypass, creator fallback, subscription usage, quiet hours, explicit autonomy off, pause, coalescing, and at-most-one perform per channel. Store behavior remains backend-paired with `store_matrix!` tests.

Update concepts, configuration, and CLI documentation in the same change.
