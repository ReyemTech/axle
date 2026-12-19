# Agent budget warnings

## Goal

Show an agent fresh subscription usage when a five-hour or weekly window reaches the configured autonomy limit, so it can wrap up before autonomy is held.

## Behavior

- Reuse `work.autonomy_limit_percent`; the threshold is inclusive.
- Only the newest fresh, unexpired subscription readings are eligible. API billing, stale or superseded observations, and ambiguous account bindings are excluded.
- Return typed five-hour and weekly window data, including below-threshold readings for rearming. Display percentages are floored; reset timestamps remain typed.
- Each window has an opaque stable crossing ID derived privately from its account key, window length, and threshold. Account refs never leave the service.
- Delivery is informational and does not initiate a wake or change autonomy gating.

## Data boundary

`GET /v1/session/usage-warnings` authenticates the requested session, scopes data to its host and harness, and uses that project's effective threshold. The endpoint rejects ambiguous account rows.
